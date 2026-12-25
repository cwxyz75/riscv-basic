//! Processes and the calls that act across them (TS3b): the process record, and `process_map`, `process_unmap`, `process_self`,
//! `object_get_info` over the process table, with the machine's part (TLB shootdowns) behind
//! a small trait.

use crate::Reply;
use abi::rights::{kind, Need, ProcessRights, Rights, VmoRights};
use abi::status::Status;
use abi::syscall as nr;
use abi::Handle;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use falloc::Reserved;
use kcore::aspace::AddressSpace;
use kcore::aspace::Vmos;
use kcore::fbox::FBox;
#[allow(unused_imports)]
use kcore::job::JobsAt;

use kcore::ipc::{self, Kobjs};
use kcore::job::{JobId, Jobs, Payer};
use kcore::mapwalk::{MapperWalk, Visit, WalkStep};
use kcore::pagetable::{Perms, PhysMem};
use kcore::sched::Tid;
use kcore::vmofam::MemAccess;
use kcore::Mm;

const PF_R: u64 = 1;
const PF_W: u64 = 2;
const PF_X: u64 = 4;

/// What the process calls need from the machine: the translations other harts may still hold for an address space that changed.
pub trait Machine {
    /// Flush the translations of the user space in `cell` that `batch` names (what its table changed, `AddressSpace::take_batch`), by the ASIDs the
    /// space may be cached under and by range, on every hart that ran the space and on this one (T312, OD158 (1), TLB2); say which other harts it
    /// reached (how many; `ran_on`'s `last_reached` has which). `remote` false leaves the other harts out (a negative control). Call it after the table changed, with the space that changed: a hart
    /// that ran only another space is not flushed, and a stale translation of this one would go unnoticed. The frames the change freed are given back
    /// only after it returns.
    fn shootdown_batch(
        &mut self,
        cell: &klock::aslock::AsCell,
        batch: &kcore::unmapbatch::UnmapBatch,
        remote: bool,
    ) -> usize;
    /// Flush what `space` (the space in `cell`, held by the caller: `Spaces::parts`) changed since its last flush (its batch, taken here).
    fn shootdown_of(&mut self, (cell, space): (&klock::aslock::AsCell, &mut AddressSpace)) {
        let batch = space.take_batch();
        self.shootdown_batch(cell, &batch, true);
    }
    /// `shootdown_of` for call number `call`, which the negative controls may leave the other harts out of (`skip_shootdown`).
    fn shootdown_of_call(
        &mut self,
        (cell, space): (&klock::aslock::AsCell, &mut AddressSpace),
        call: usize,
    ) {
        let batch = space.take_batch();
        let remote = !self.skip_shootdown(call);
        self.shootdown_batch(cell, &batch, remote);
    }
    /// The CPU time the process whose CPU clock is `tag` has run, its ended threads included (OF2: the clock's own total, which is what a timer on the process
    /// counts, so the PROCESS topic and the clock agree whatever happened to the process object's own sum); `None` where there is no such clock.
    fn process_clock_ns(&self, _tag: kcore::cpuclock::ClockTag) -> Option<u64> {
        None
    }
    /// `pages` executable pages were just made visible (PL7): make every hart's instruction fetches agree with memory.
    fn icache_sync(&mut self, _pages: u64) {}
    /// `process_sync_icache` (T208): `fence.i` on this hart and on every other online hart that has run the space in `cell` (its `ran_on`, read after the caller's
    /// stores: TLB2), so that code written through another mapping is what those harts fetch next. One firmware call, whatever the range.
    fn icache_sync_space(&mut self, _cell: &klock::aslock::AsCell) {}
    /// A number below `n` from the kernel's entropy pool (HD1), for the placement of a mapping that asked for ANYWHERE; 0 where there is no pool.
    fn random_below(&mut self, _n: u64) -> u64 {
        0
    }
    /// A SNAPSHOT of VMO `source` that made `child` put its fence up (T335 C, `crate::walks`): `true` when the machine takes the walk over the
    /// source's mappings to run after the call's section, a space at a time, before the call answers (the kernel: `Spaces` holds one space or two
    /// there); `false` (the default) and the section runs the walk whole, holding every space it visits (the host tests' one-go form).
    fn defer_snapshot(
        &mut self,
        _source_child: (kcore::aspace::VmoRef, kcore::aspace::VmoRef),
    ) -> bool {
        false
    }
    /// Negative control (MM8): leave out the write-protection of a SNAPSHOT's source mappings. Never true in a real kernel.
    fn skip_cow_protect(&self) -> bool {
        false
    }
    /// CPU nanoseconds the live thread `tid` has run (AB6: `object_get_info`'s THREAD and PROCESS topics, AC5); 0 where there is no scheduler.
    fn thread_cpu_ns(&self, _tid: Tid) -> u64 {
        0
    }
    /// The CPU time of the live threads of process `p`, summed (the PROCESS topic). The default reads the set under the process's `PROC`; a machine
    /// that runs the call with locks held that come after `PROC` (the kernel's: the object's lock and the caller's `AS`) answers from what it read
    /// before them.
    fn live_cpu_ns(&self, p: &Process) -> u64 {
        p.lock()
            .live_tids
            .iter()
            .fold(0u64, |s, &t| s.saturating_add(self.thread_cpu_ns(t)))
    }
    /// Is `tid` one of the live threads of process `p` (the THREAD topic)? As [`Machine::live_cpu_ns`].
    fn thread_is_live(&self, p: &Process, tid: Tid) -> bool {
        p.lock().live_tids.contains(&tid)
    }
    /// The same for the calling thread (the THREAD topic with handle 0).
    fn current_thread_cpu_ns(&self) -> u64 {
        0
    }
    /// The calling thread's id (the THREAD topic with handle 0); 0 where there is no scheduler.
    fn current_tid(&self) -> Tid {
        0
    }
    /// A call on process `pid`'s ranges was refused because the call of operation `token` holds them (an unmap or a REPLACE under way, NR5): the thread posts the need
    /// that the kernel's remake keys on, so that it sleeps until that call ends (lending it its priority) and makes the call again, the caller seeing no refusal. The
    /// default (the host tests) posts nothing.
    fn held_off(&mut self, _pid: u64, _token: u32) {}
    /// The final section of a large call found the tables its earlier sections built stale (T372, NR9): the mark for the call's own rounds. The default (the host tests) keeps none.
    fn tables_stale(&mut self) {}
    /// Take the mark `tables_stale` left, and say whether there was one.
    fn take_tables_stale(&mut self) -> bool {
        false
    }
    /// The checks before a large call's final section (`tables_current`) may post a look that ran out of budget: the look is kept in the family and goes on in the call itself, so the need is no one's to wait for. Dropped here, so a need left at the end of the call is the call's own (NR9).
    fn drop_check_need(&mut self) {}
    /// Does a call that finds, in its own section, that its mapping needs tables built in slices build them there (the host tests)? The kernel's does not: its slices are
    /// sections of their own with a switch point between two (KW1), so a small call that plans after all leaves the mark `tables_stale` and answers nothing, and the kernel
    /// plans it again as a large one (NR9).
    fn plans_in_call(&self) -> bool {
        true
    }
    /// The live thread `tid`'s base priority, effective priority and scheduling flags (the THREAD topic); `None` when the scheduler does not
    /// know it (it has ended) or there is no scheduler.
    fn thread_sched(&self, _tid: Tid) -> Option<crate::info::SchedReading> {
        None
    }
    /// The display name of the live thread `tid` (OF6: the NAME topic of a thread; a thread's name is in its scheduler record, which exists for a thread that has not yet
    /// run and for one with no object, the main thread and a detached one); `None` where the scheduler does not know the thread (it has ended) or there is none.
    /// **For display only (NM1).**
    fn thread_name(&self, _tid: Tid) -> Option<kcore::name::DisplayName> {
        None
    }
    /// Replace the display name of the live thread `tid` whole (OF6, `object_set_name`); `false` where the scheduler does not know the thread. Nothing allocates.
    fn set_thread_name(&mut self, _tid: Tid, _name: kcore::name::DisplayName) -> bool {
        false
    }
    /// The monotonic time now, in nanoseconds (the TIMER topic's `expirations` is the count at this time); 0 where there is no clock.
    fn now_ns(&self) -> u64 {
        0
    }
    /// The harts that are online (the JOB topic's `processors`); 1 where there is no machine.
    fn harts_online(&self) -> u64 {
        1
    }
    /// The RAM pages the kernel manages (the MACHINE topic's `ram_pages`, KLIM9); 0 where there is no machine.
    fn ram_pages(&self) -> u64 {
        0
    }
    /// The machine's commit limit in pages (the MACHINE topic; the JOB topic's page limit in force is never above it); `u64::MAX` (none) where there is
    /// no machine.
    fn commit_limit(&self) -> u64 {
        u64::MAX
    }
    /// The pages of the commit limit not yet promised (the MACHINE topic and the JOB topic's room); `u64::MAX` (none) where there is no machine.
    fn commit_room(&self) -> u64 {
        u64::MAX
    }
    /// CPU nanoseconds the threads of job `job` and of the jobs below it have run, ever (SCHED-SMP-SPEC 4.10; the JOB topic's `cpu_ns`). One load, kept as the jobs
    /// charge (KLIM12): no walk of the jobs.
    fn job_subtree_cpu_ns(&self, _job: JobId) -> u64 {
        0
    }
    /// Nanoseconds job `job`'s threads have run at a real-time base priority in the current 100 ms window (the JOB topic's `rt_used`).
    fn job_rt_used(&self, _job: JobId) -> u64 {
        0
    }
    /// Negative control: leave out the shootdown that call number `call` (`VMO_DECOMMIT` or `PROCESS_PROTECT`) owes the other harts before a
    /// frame is freed or a permission is taken away. Never true in a real kernel.
    fn skip_shootdown(&self, _call: usize) -> bool {
        false
    }
}

/// A call acting on the process table: every process, the kernel objects, the memory and the ledger, and which process is calling.
pub struct PCtx<'a, M: PhysMem, X: Machine> {
    pub objs: Kobjs<'a>,
    pub procs: &'a crate::ProcTable,
    /// The address spaces the section holds (`crate::call_spaces` names them; T335 slice B, T214 (1)): a space is reached only through these.
    pub spaces: &'a mut crate::Spaces,
    /// The calling process.
    pub me: u64,
    /// The VMOs (a family at a time, T305 B), the job ledger and the frames.
    pub mem: &'a mut dyn MemAccess<M>,
    pub machine: &'a mut X,
}

impl<M: PhysMem, X: Machine> PCtx<'_, M, X> {
    /// The memory section and the address spaces let go (OSP4 part 2: what the call reaches next is an object's lock, which comes before both); a
    /// later reach takes them again.
    pub fn end(&mut self) {
        self.mem.end();
        self.spaces.release();
    }
}

/// A memory call's context with **no `OBJ0`** (OMM3): the caller as its process's header gives it (its handle table, its job: `user::CallCx` in the kernel),
/// the other processes through [`crate::Procs`] (their header, read with no lock), the registry with the call's own section, the address spaces the
/// section holds, the memory and the machine. No process record is read: a target's end is its cell's `ending()` ([`crate::Spaces::ending`]).
pub struct CallCtx<'a, M: PhysMem, X: Machine> {
    /// The registry with the call's section: the handles' lookups (over its slot cells, no lock: OD276) and the objects the call makes.
    pub objs: Kobjs<'a>,
    /// The caller's handle table (`None`: the caller is not in the process table, and every call that needs it is BAD_STATE).
    pub handles: Option<&'a klock::htcell::HtCell>,
    /// The other processes: presence, job, space.
    pub procs: &'a dyn crate::Procs,
    /// The calling process.
    pub pid: u64,
    /// The caller's job.
    pub job: JobId,
    /// The address spaces the section holds (`crate::call_spaces_with` names them).
    pub spaces: &'a mut crate::Spaces,
    /// The VMOs (a family at a time), the job ledger and the frames.
    pub mem: &'a mut dyn MemAccess<M>,
    pub machine: &'a mut X,
}

impl<'a, M: PhysMem, X: Machine> CallCtx<'a, M, X> {
    /// The memory section and the address spaces let go (as `PCtx::end`).
    pub fn end(&mut self) {
        self.mem.end();
        self.spaces.release();
    }

    /// The caller's handle table, or BAD_STATE (the caller is not in the process table).
    pub fn caller(&self) -> Result<&'a klock::htcell::HtCell, Status> {
        self.handles.ok_or(Status::BadState)
    }
}

/// What a memory call's entry points take (OMM3): a [`CallCtx`] (the kernel's, with no `OBJ0`), or a [`PCtx`] made into one (the host tests' worlds and the
/// legacy dispatcher, `proc_call`).
pub trait AsCall<M: PhysMem, X: Machine> {
    /// The call's context, borrowed.
    fn call(&mut self) -> CallCtx<'_, M, X>;
}

impl<M: PhysMem, X: Machine> AsCall<M, X> for CallCtx<'_, M, X> {
    fn call(&mut self) -> CallCtx<'_, M, X> {
        CallCtx {
            objs: self.objs.reborrow(),
            handles: self.handles,
            procs: self.procs,
            pid: self.pid,
            job: self.job,
            spaces: &mut *self.spaces,
            mem: &mut *self.mem,
            machine: &mut *self.machine,
        }
    }
}

impl<M: PhysMem, X: Machine> AsCall<M, X> for PCtx<'_, M, X> {
    fn call(&mut self) -> CallCtx<'_, M, X> {
        let PCtx {
            objs,
            procs,
            spaces,
            me,
            mem,
            machine,
        } = self;
        let procs: &crate::ProcTable = procs;
        let caller = procs.get(me);
        CallCtx {
            objs: objs.reborrow(),
            handles: caller.map(|p| &*p.handles),
            job: caller.map_or(JobId::ROOT, |p| p.job),
            procs,
            pid: *me,
            spaces,
            mem: &mut **mem,
            machine: &mut **machine,
        }
    }
}

/// Shards of the process table per hart (OSP5 item 3, OD316: at least four; the count is rounded up to a power of two).
pub const PROC_SHARDS_PER_HART: usize = 4;

/// One process in the table (OLF1): the header a reader with no lock takes (`klock::ptab::ProcHead`) and the body it points into. The two are
/// published together and retired together.
pub struct ProcRec {
    head: klock::ptab::ProcHead,
    body: FBox<Process>,
}

impl core::ops::Deref for ProcRec {
    type Target = klock::ptab::ProcHead;
    fn deref(&self) -> &klock::ptab::ProcHead {
        &self.head
    }
}

impl ProcRec {
    pub fn body(&self) -> &Process {
        &self.body
    }
}

/// The process table's shared index: what a hart reads by process id, with no lock (`klock::ptab::Shared::head`).
pub type ProcShared = klock::ptab::Shared<ProcRec, klock::aslock::HookMachine>;

type Tab = klock::ptab::ProcTab<ProcRec, klock::aslock::HookMachine, klock::ptab::KernelRetire>;

/// The room for one record, made before the insert (KT9: making a process can say no).
pub struct ProcRoom(klock::ptab::PRoom<ProcRec>);

/// The process table (OSP5 item 3, `klock::ptab`; OLF1: no owner-only map, the records are the shared index's). Every operation takes `&self`:
/// an insert and a remove take the shard's `PROCS` lock, a lookup and a walk take none.
///
/// **The rule of [`ProcTable::get`] and the walks:** the caller is inside an epoch read section for as long as it uses the reference (the kernel pins
/// its whole section of a call with no `OBJ0`, and its every section of the object lock: a teardown takes no `OBJ0`, OLF3), or is a thread of the
/// process, which is not torn down while it is counted; a host test is the one thread of control.
pub struct ProcTable(Tab);

impl Default for ProcTable {
    fn default() -> Self {
        ProcTable::new()
    }
}

impl core::ops::Index<&u64> for ProcTable {
    type Output = Process;
    #[allow(clippy::expect_used)] // INVARIANT: as a map's indexing: the key is there
    fn index(&self, pid: &u64) -> &Process {
        self.get(pid).expect("no such process")
    }
}

/// A record taken out of the table: readers that found it before may still be reading it.
pub struct RemovedProc(klock::ptab::Removed<ProcRec, klock::ptab::KernelRetire>);

impl core::ops::Deref for RemovedProc {
    type Target = Process;
    fn deref(&self) -> &Process {
        self.0.body()
    }
}

impl RemovedProc {
    /// Wait for a grace period and take the body by value (`klock::ptab::Removed::reclaim`): no reader holds it after. Holds no lock while it
    /// waits; after `bound` looks the record is handed back.
    pub fn reclaim<Q: klock::ptab::Quiesce>(
        self,
        q: &mut Q,
        bound: u64,
    ) -> Result<FBox<Process>, (Self, klock::ptab::Stuck)> {
        match self.0.reclaim(q, bound) {
            Ok(r) => Ok(r.body),
            Err((r, e)) => Err((RemovedProc(r), e)),
        }
    }
}

impl ProcTable {
    /// An empty table of `PROC_SHARDS_PER_HART` shards (the host tests' worlds: one hart).
    pub fn new() -> ProcTable {
        ProcTable::for_harts(1)
    }

    /// An empty table for a machine of `harts` harts: `PROC_SHARDS_PER_HART` shards per hart, rounded up to a power of two (the kernel's, at boot).
    pub fn for_harts(harts: usize) -> ProcTable {
        ProcTable(Tab::new(
            harts.max(1).saturating_mul(PROC_SHARDS_PER_HART),
            klock::ptab::KernelRetire,
        ))
    }

    /// The shared index (the kernel keeps a share of it for good: `user::proc_head`).
    pub fn shared(&self) -> &alloc::sync::Arc<ProcShared> {
        self.0.shared()
    }

    /// Process `pid`'s body (see the rule on the type).
    pub fn get(&self, pid: &u64) -> Option<&Process> {
        self.0.shared().head_held(*pid).map(ProcRec::body)
    }

    /// Process `pid`'s body, to change, while nothing else holds a share of the table (boot, and tests that build a world by hand).
    pub fn get_mut(&mut self, pid: &u64) -> Option<&mut Process> {
        self.0.get_mut(*pid).map(|r| &mut *r.body)
    }

    pub fn contains_key(&self, pid: &u64) -> bool {
        self.get(pid).is_some()
    }

    /// The process with the lowest id at or above `pid` (see the rule on the type).
    pub fn next_at_or_after(&self, pid: u64) -> Option<(u64, &Process)> {
        self.0
            .shared()
            .next_at_or_after_held(pid)
            .map(|r| (r.pid(), r.body()))
    }

    /// The processes from id `from` up, in order.
    pub fn range_from(&self, from: u64) -> impl Iterator<Item = (u64, &Process)> + '_ {
        let mut next = Some(from);
        core::iter::from_fn(move || {
            let (pid, p) = self.next_at_or_after(next?)?;
            next = pid.checked_add(1);
            Some((pid, p))
        })
    }

    pub fn iter(&self) -> impl Iterator<Item = (u64, &Process)> + '_ {
        self.range_from(0)
    }

    pub fn keys(&self) -> impl Iterator<Item = u64> + '_ {
        self.iter().map(|x| x.0)
    }

    pub fn values(&self) -> impl Iterator<Item = &Process> + '_ {
        self.iter().map(|x| x.1)
    }

    pub fn len(&self) -> usize {
        self.0.shared().count()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Room for one record.
    pub fn room() -> Result<ProcRoom, kcore::fmap::NoMem> {
        Tab::room().map(ProcRoom)
    }

    /// Put process `pid` in the table, in the room made for it: allocates nothing.
    pub fn insert(&self, pid: u64, body: FBox<Process>, room: ProcRoom) {
        // (the oracle's check that no memory lock or the ledger's gate is held at an insert or a remove)
        kcore::order::check_take(kcore::order::After::As);
        let head = klock::ptab::ProcHead::new(pid, body.job, &body.aspace, &body.handles);
        self.0.insert(pid, ProcRec { head, body }, room.0);
    }

    /// `room` and `insert`.
    pub fn try_insert(&self, pid: u64, body: FBox<Process>) -> Result<(), kcore::fmap::NoMem> {
        let room = ProcTable::room()?;
        self.insert(pid, body, room);
        Ok(())
    }

    /// Take process `pid` out of the table. Allocates nothing.
    pub fn remove(&self, pid: &u64) -> Option<RemovedProc> {
        kcore::order::check_take(kcore::order::After::As);
        self.0.remove(*pid).map(RemovedProc)
    }
}

/// Put a process in the table (the boot loader and the host tests, which have nobody to tell). Panics when there is no memory.
#[allow(clippy::expect_used)] // INVARIANT: boot and test setup only: allocation failure there is a failure to start
#[allow(clippy::large_stack_frames)] // KT13: boot or test only, on a stack nothing else is under (the boot loader's and the host tests' records)
pub fn put_process(procs: &ProcTable, pid: u64, p: Process) {
    let mut b = FBox::try_new(p).expect("memory for a process record");
    b.set_instance(pid);
    procs
        .try_insert(pid, b)
        .expect("memory for a process table entry");
}

/// What a process record holds that never changes while it is in the table.
pub struct ProcParts {
    /// The address space behind its `AS` lock (L17), with the process's lifecycle words and tag: shared by `Arc` so a syscall can hold the locks
    /// of the spaces it touches.
    pub aspace: alloc::sync::Arc<klock::aslock::AsCell>,
    /// The process's handle table behind its `HT` lock (OSP3).
    pub handles: FBox<klock::htcell::HtCell>,
    /// The job this process is charged to (it holds one use of it): its process, its threads and, through the VMOs made for it, its memory.
    pub job: JobId,
    /// The process's object (for TERMINATED and kill-on-close), if it has one.
    pub obj: Option<kcore::object::ObjId>,
    /// Started by `process_start`: its own thread tears it down when it ends and nobody joins that thread.
    pub detached: bool,
    /// The process's CPU clock (OF2): its tag in `UserState::clocks`; 0 when the table had no free record.
    pub clock: kcore::cpuclock::ClockTag,
}

/// What changes in a process record, under its `PROC` lock (OLF1).
#[derive(Default)]
pub struct ProcInner {
    /// The user threads of this process that exist and have not ended (T191). Changed with [`Process::thread_joins`] and
    /// [`Process::thread_leaves`], which keep the count readable with no lock.
    pub live_tids: kcore::fmap::FSet<Tid>,
    /// The stacks `thread_spawn` provisioned, by thread: freed when the thread ends (or with the process).
    pub stacks: kcore::fmap::FMap<Tid, SpawnStack>,
    /// Where the next stack search in the arena starts (just above the last stack handed out).
    pub stack_hint: u64,
    pub vmos: Vec<kcore::aspace::VmoRef>,
    /// The creator's end of the bootstrap channel (a handle in `UserState::ktable`), until a test or server takes it with `take_bootstrap`.
    pub kernel_end: Option<Handle>,
    /// The kernel's end of the channel exceptions of this process's threads are delivered on (EX2). Set with [`Process::set_exc_channel`].
    pub exc_channel: Option<Handle>,
}

impl ProcInner {
    /// Room for one more thread in the sets (before the call that adds it changes anything).
    pub fn reserve_thread(&mut self) -> Result<(), Status> {
        self.live_tids.reserve(1).map_err(|_| Status::NoMemory)?;
        self.stacks.reserve(1).map_err(|_| Status::NoMemory)
    }
}

/// A process's record (OLF1): what never changes while it is in the table, plain; what its start writes once; and the rest under `PROC`.
pub struct Process {
    pub aspace: alloc::sync::Arc<klock::aslock::AsCell>,
    pub handles: FBox<klock::htcell::HtCell>,
    pub job: JobId,
    pub detached: bool,
    pub clock: kcore::cpuclock::ClockTag,
    /// The process's object, written once (at the install, or by the first `process_self` of a process that was made without one): the slot's index
    /// plus one (0: none), then the generation.
    obj: [AtomicU64; 2],
    /// The first thread's entry and argument and the system library's range: written by `process_start` before the state goes `Running`.
    entry: AtomicU64,
    arg: AtomicU64,
    lib: [AtomicU64; 3],
    /// Is `exc_channel` set: what a spawn looks at with no lock.
    has_exc: AtomicBool,
    /// Boxed: the record is small, so that the calls that make and move one keep small frames (KT13).
    inner: ProcLock,
    /// The process's teardown when it is not its last thread's own (OLF3): queued to the teardown worker by the one side that owes it (a kill of a
    /// process never started, a start that lost to a kill), with the process's id in its word. It is in the body, so the queue allocates nothing; the
    /// body leaves the table only in the teardown it runs.
    pub teardown_work: klock::workq::Item,
}

/// A process's `PROC` lock in its box.
pub type ProcLock = FBox<klock::Spin<ProcInner, klock::aslock::HookMachine>>;

/// The guard of a process's `PROC` lock.
pub type ProcGuard<'a> = klock::Guard<'a, ProcInner, klock::aslock::HookMachine>;

/// The two words a process's object is kept in (0: none; else the slot's index plus one, then the generation).
fn obj_words(obj: Option<kcore::object::ObjId>) -> [u64; 2] {
    obj.map_or([0, 0], |o| {
        let [i, g] = o.to_words();
        [i.saturating_add(1), g]
    })
}

impl Process {
    /// A record whose lock's instance is set when the process has its id ([`Process::set_instance`]).
    pub fn new(parts: ProcParts, inner: ProcInner) -> Process {
        // (what the record says beside its lock is read before the lock is made: a record nobody else has is not locked, and the boot loader makes one
        // while it holds the memory locks, which are after `PROC`)
        let (has_exc, threads) = (inner.exc_channel.is_some(), inner.live_tids.len());
        #[allow(clippy::expect_used)]
        // INVARIANT: the boot loader and the host tests only (`process_create` makes its box with `Process::lock_box`, which refuses)
        let lock = Process::lock_box(inner).expect("memory for a process's lock at boot");
        let process = Process::with_lock(parts, lock);
        process.has_exc.store(has_exc, Ordering::SeqCst);
        #[allow(clippy::cast_possible_truncation)]
        // INVARIANT: a count of live threads is far below 2^32
        process.aspace.life().set_threads(threads as u32);
        process
    }

    /// The record's `PROC` lock around `inner`, in its box (`None`: no memory). A frame of its own (KT13): the record stays small.
    #[inline(never)]
    pub fn lock_box(inner: ProcInner) -> Option<ProcLock> {
        let room = FBox::room()?;
        Some(room.fill_with(move || klock::Spin::new(klock::Class::Proc, 0, inner)))
    }

    /// [`Process::new`] with the lock made by the caller, around a part that has no thread and no exception channel (a new process's).
    #[inline(never)]
    pub fn with_lock(parts: ProcParts, inner: ProcLock) -> Process {
        let ProcParts {
            aspace,
            handles,
            job,
            obj,
            detached,
            clock,
        } = parts;
        // (the object's words made in place, not stored into a moved record: KT13)
        let [index, gen] = obj_words(obj);
        Process {
            aspace,
            handles,
            job,
            detached,
            clock,
            obj: [AtomicU64::new(index), AtomicU64::new(gen)],
            entry: AtomicU64::new(0),
            arg: AtomicU64::new(0),
            lib: [AtomicU64::new(0), AtomicU64::new(0), AtomicU64::new(0)],
            has_exc: AtomicBool::new(false),
            inner,
            teardown_work: klock::workq::Item::teardown(),
        }
    }

    /// The process's object (for TERMINATED and kill-on-close), if it has one.
    pub fn obj(&self) -> Option<kcore::object::ObjId> {
        let [index, gen] = &self.obj;
        let index = index.load(Ordering::Acquire).checked_sub(1)?;
        kcore::object::ObjId::from_words([index, gen.load(Ordering::Relaxed)])
    }

    /// Give the process its object. Once: the writers are the install and a `process_self` of the process, which holds its own `HT`.
    pub fn set_obj(&self, o: kcore::object::ObjId) {
        let [i, g] = o.to_words();
        let [index, gen] = &self.obj;
        gen.store(g, Ordering::Relaxed);
        index.store(i.saturating_add(1), Ordering::Release);
    }

    /// The lock's instance is the process id (before the record is in the table).
    #[allow(clippy::cast_possible_truncation)] // INVARIANT: the instance only names the lock in the order checker
    pub fn set_instance(&mut self, pid: u64) {
        self.inner.set_instance(pid as u32);
    }

    /// Take the process's `PROC` lock (after `HT`, before `THREAD`, so before `AS`, the objects and the ledger). Never two; never in an interrupt.
    #[track_caller]
    pub fn lock(&self) -> ProcGuard<'_> {
        self.inner.lock()
    }

    /// The state word's value.
    pub fn state(&self) -> ProcState {
        match self.aspace.life().state() {
            kcore::procstate::CREATED => ProcState::Created,
            kcore::procstate::STARTING => ProcState::Starting,
            kcore::procstate::RUNNING => ProcState::Running,
            kcore::procstate::ENDING => ProcState::Ending,
            _ => ProcState::Dead,
        }
    }

    /// `process_kill`'s code, if it asked for the process to end.
    pub fn killed(&self) -> Option<i32> {
        self.aspace.killed()
    }

    pub fn exit_code(&self) -> Option<i32> {
        self.aspace.exit_code()
    }

    /// `process_suspend` stopped it.
    pub fn stopped(&self) -> bool {
        self.aspace.life().stopped()
    }

    pub fn tag(&self) -> kcore::asid::AsTag {
        self.aspace.tag()
    }

    /// The record with the tag `tag` and the state `state` (the boot loader and the host tests, which make started processes by hand).
    pub fn started_with(self, tag: kcore::asid::AsTag, state: ProcState) -> Process {
        self.aspace.set_tag(tag);
        if state == ProcState::Running {
            let _ = self.aspace.life().start_begin();
            let _ = self.aspace.life().start_commit();
        }
        self
    }

    pub fn entry(&self) -> u64 {
        self.entry.load(Ordering::Acquire)
    }

    pub fn arg(&self) -> u64 {
        self.arg.load(Ordering::Acquire)
    }

    /// Where the system library (AB7) is mapped in this process (all zero when it is not).
    pub fn libsys(&self) -> LibRange {
        let [base, text_start, text_end] = &self.lib;
        LibRange {
            base: base.load(Ordering::Acquire),
            text_start: text_start.load(Ordering::Acquire),
            text_end: text_end.load(Ordering::Acquire),
        }
    }

    /// What a start writes, before the state goes `Running`.
    pub fn set_start(&self, entry: u64, arg: u64, lib: LibRange) {
        self.entry.store(entry, Ordering::Release);
        self.arg.store(arg, Ordering::Release);
        let [base, text_start, text_end] = &self.lib;
        base.store(lib.base, Ordering::Release);
        text_start.store(lib.text_start, Ordering::Release);
        text_end.store(lib.text_end, Ordering::Release);
    }

    /// Does an exception channel of the process's own exist (no lock)?
    pub fn has_exc_channel(&self) -> bool {
        self.has_exc.load(Ordering::SeqCst)
    }

    /// Set the process's exception channel under its lock; the old one back.
    pub fn set_exc_channel(&self, g: &mut ProcInner, h: Option<Handle>) -> Option<Handle> {
        self.has_exc.store(h.is_some(), Ordering::SeqCst);
        core::mem::replace(&mut g.exc_channel, h)
    }

    /// Thread `tid` joins (under `PROC`, in the room reserved for it).
    #[allow(clippy::cast_possible_truncation)] // INVARIANT: as `new`
    pub fn thread_joins(&self, g: &mut ProcInner, tid: Tid, stack: Option<SpawnStack>) {
        g.live_tids.insert_reserved(tid).reserved();
        if let Some(st) = stack {
            g.stacks.insert_reserved(tid, st).reserved();
        }
        self.aspace.life().set_threads(g.live_tids.len() as u32);
    }

    /// Thread `tid` leaves the set (under `PROC`). How many are left.
    #[allow(clippy::cast_possible_truncation)] // INVARIANT: as `new`
    pub fn thread_leaves(&self, g: &mut ProcInner, tid: Tid) -> usize {
        g.live_tids.remove(&tid);
        self.aspace.life().set_threads(g.live_tids.len() as u32);
        g.live_tids.len()
    }

    /// User threads that exist and have not ended, including one that has not run yet (no lock: the count stored with every change of the set).
    pub fn threads_alive(&self) -> usize {
        self.aspace.life().threads() as usize
    }
}

/// Where the system library lies in a process: the base the kernel chose, and the text range (the only place `ecall` is allowed from, AB8).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct LibRange {
    pub base: u64,
    pub text_start: u64,
    pub text_end: u64,
}

/// What `process_start` maps into the new process before it runs (AB7: the system library). The kernel provides it; the host tests use [`NoMap`].
pub trait StartMap<M: PhysMem> {
    /// Map into `aspace` (of a process of `job`); returns where, and how many bytes of address space the mapping spans. The page tables are built and
    /// charged to `job` here, exactly (T297). The segments' families are reached through `mem` (T305 B).
    fn map(
        &mut self,
        aspace: &mut AddressSpace,
        mem: &mut dyn MemAccess<M>,
        job: JobId,
    ) -> Result<(LibRange, u64), Status>;
    /// Take back what `map` mapped, tables included (the process has not run).
    fn unmap(
        &mut self,
        aspace: &mut AddressSpace,
        mem: &mut dyn MemAccess<M>,
        job: JobId,
        range: LibRange,
        span: u64,
    );
    /// The bytes of address space one mapping spans, for a start given up after `map` (its `unmap`'s `span`).
    fn span(&self) -> u64 {
        0
    }
}

/// One loadable segment of the system library, as the mapper sees it: a VMO, placed `first` pages after the library's base.
pub struct LibSeg {
    pub vmo: kcore::aspace::VmoRef,
    pub first: u64,
    pub pages: u64,
    pub perms: Perms,
}

/// Map the segments `segs` of a library at `base` (spanning `span` bytes) into `aspace`, a process's that has not run (T297): the region records are
/// charged first, each segment is mapped and then its page tables built and charged, exactly. On an error every segment is unmapped again, its tables
/// and records given back, and nothing is left charged. The process has not run, so no hart has a walk through anything freed here (TLB2).
#[inline(never)]
pub fn lib_map<M: PhysMem>(
    mem: &mut dyn MemAccess<M>,
    job: JobId,
    aspace: &mut AddressSpace,
    (base, span, segs): (u64, u64, &[LibSeg]),
) -> Result<(), Status> {
    aspace
        .reserve_regions(mem.ledger(), segs.len())
        .map_err(region_status)?;
    for (i, s) in segs.iter().enumerate() {
        let at = base.saturating_add(s.first.saturating_mul(4096));
        let f = mem.fam(s.vmo);
        let made = aspace
            .map_region(f.vmos, at, s.pages, s.vmo, 0, s.perms)
            .and_then(|()| {
                aspace
                    .reserve_tables(f.mm, f.jobs, job, at, s.pages)
                    .inspect_err(|_| {
                        let _ = aspace.unmap_region(f.mm, f.vmos, f.jobs, at);
                    })
            });
        if let Err(e) = made {
            lib_unmap(
                mem,
                job,
                aspace,
                (base, span, segs.get(..i).unwrap_or_default()),
            );
            aspace.settle_regions(mem.ledger());
            return Err(region_status(e));
        }
    }
    Ok(())
}

/// Take back what `lib_map` mapped (the segments `done`): the regions, their records, and the tables.
#[inline(never)]
pub fn lib_unmap<M: PhysMem>(
    mem: &mut dyn MemAccess<M>,
    job: JobId,
    aspace: &mut AddressSpace,
    (base, span, done): (u64, u64, &[LibSeg]),
) {
    for d in done {
        let at = base.saturating_add(d.first.saturating_mul(4096));
        let _ = aspace.unmap_region_in(mem, at);
    }
    let (jobs, mm) = mem.jobs_mm();
    aspace.release_tables(mm, jobs, job, base, span / 4096);
}

/// Maps nothing.
pub struct NoMap;

impl<M: PhysMem> StartMap<M> for NoMap {
    fn map(
        &mut self,
        _: &mut AddressSpace,
        _: &mut dyn MemAccess<M>,
        _: JobId,
    ) -> Result<(LibRange, u64), Status> {
        Ok((LibRange::default(), 0))
    }
    fn unmap(
        &mut self,
        _: &mut AddressSpace,
        _: &mut dyn MemAccess<M>,
        _: JobId,
        _: LibRange,
        _: u64,
    ) {
    }
}

/// The stack a `thread_spawn` provisioned: its region in the address space, its length, the guard it asked for (kept clear on both sides of it
/// by every later placement: T83 (8)), and the VMO behind it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SpawnStack {
    pub region: u64,
    pub len: u64,
    pub guard: u64,
    pub vmo: kcore::aspace::VmoRef,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ProcState {
    /// Created and possibly populated, no thread yet.
    Created,
    /// A `process_start` has it (OLF1).
    Starting,
    Running,
    /// The last thread has ended; the teardown has not taken it.
    Ending,
    /// The teardown has it, or it was killed before it started.
    Dead,
}

/// A chunked decommit or shrink that `vmo_range_begin` started: the VMO is busy until `vmo_range_end`.
#[derive(Debug, Clone, Copy)]
pub struct RangeCall {
    pub id: kcore::aspace::VmoRef,
    /// The pages the call takes away: `first .. end` (a decommit's range, a shrink's tail), whose swap slots go back and whose waiters for them look again (AVR6, S8).
    pub first: u64,
    pub end: u64,
}

fn range_status(e: kcore::aspace::VmoError) -> Status {
    use kcore::aspace::VmoError;
    match e {
        VmoError::Gone => Status::BadHandle,
        VmoError::NotResizable | VmoError::ReadOnly | VmoError::Sealed => Status::AccessDenied,
        VmoError::HasChildren | VmoError::Unclean => Status::BadState,
        VmoError::NoMemory => Status::NoMemory,
        VmoError::Quota => Status::Quota,
        VmoError::Busy => crate::refuse(),
        _ => Status::InvalidArgs,
    }
}

/// The pages `vmo_range_begin` takes away from VMO `id` (the first, how many) and, for `vmo_set_size`, the new size, checked. A frame of its own
/// (KT13).
#[inline(never)]
fn range_window(
    vmos: &Vmos,
    id: u64,
    n: usize,
    a: &[u64; 6],
) -> Result<(u64, u64, Option<u64>), Status> {
    let size = vmos.pages(id).ok_or(Status::BadHandle)?;
    if n == nr::VMO_DECOMMIT {
        // (a LARGE VMO's blocks are fixed for its life, T318)
        if vmos.kind(id) != Some(kcore::aspace::VmoKind::Plain) || vmos.is_large(id) {
            return Err(Status::NotSupported);
        }
        let (offset, len) = (a[1], a[2]);
        if !offset.is_multiple_of(4096) || !len.is_multiple_of(4096) || len == 0 {
            return Err(Status::InvalidArgs);
        }
        let first = offset / 4096;
        let count = len / 4096;
        if first.checked_add(count).is_none_or(|end| end > size) {
            return Err(Status::InvalidArgs);
        }
        Ok((first, count, None))
    } else {
        // (a VMO that is not resizable, which every device and DMA VMO is, is refused before the size is looked at)
        if !vmos.is_resizable(id) {
            return Err(Status::AccessDenied);
        }
        let bytes = a[1];
        if bytes == 0 || !bytes.is_multiple_of(4096) || bytes > abi::user::TOP {
            return Err(Status::InvalidArgs);
        }
        let new = bytes / 4096;
        // growing takes nothing away; shrinking takes the tail
        Ok((new.min(size), size.saturating_sub(new), Some(new)))
    }
}

/// `vmo_decommit` / `vmo_set_size`, first part (T207 PR 3a): resolve and check the arguments, refuse what is refused, and mark the VMO busy.
/// `Ok(None)`: nothing to take away (a growth, or an empty range); otherwise the steps follow (`vmo_range_step` until it says done, then
/// `Vmos::range_end`, whatever the steps answered).
pub fn vmo_range_begin<M: PhysMem, X: Machine>(
    c: &mut impl AsCall<M, X>,
    n: usize,
    a: [u64; 6],
) -> Result<Option<RangeCall>, Status> {
    let c = &mut c.call();
    // (a section of its own: what an earlier one of the call left open is let go, as the kernel's new session holds nothing; OSP4 part 2)
    c.end();
    let caller = c.caller()?;
    // (T326, OD241: WRITE says the contents may change, RESIZE that the size and the committed pages may: a file server's writable handle has the first
    // and never the second)
    let need = VmoRights::RESIZE | Rights::WRITE;
    let id = ipc::vmo_of(&c.objs, caller, Handle(a[0]), need)?;
    let f = c.mem.fam(id);
    let (first, count, new_size) = range_window(f.vmos, id.id, n, &a)?;
    // (a VMO with children may grow, since a child's window was fixed when it was made and a growth adds nothing to it, but not shrink, since a child
    // may still read the pages that would go: refused before anything is unmapped)
    if new_size.is_some() && count > 0 && f.vmos.has_children(id.id) {
        return Err(Status::BadState);
    }
    range_start(c.procs, f, id, (first, count), new_size)
}

/// `vmo_range_begin`'s last part: the check of strangers' mappings and the store's `range_begin`. A frame of its own (KT13).
#[inline(never)]
fn range_start<M: PhysMem>(
    procs: &dyn crate::Procs,
    f: kcore::vmofam::Sec<'_, M>,
    id: kcore::aspace::VmoRef,
    (first, count): (u64, u64),
    new_size: Option<u64>,
) -> Result<Option<RangeCall>, Status> {
    if count > 0 {
        range_strangers(procs, &mut *f.vmos, id, (first, count), new_size.is_some())?;
    }
    match f
        .vmos
        .range_begin(f.jobs, id.id, first, first.saturating_add(count), new_size)
    {
        Ok(true) => Ok(Some(RangeCall {
            id,
            first,
            end: first.saturating_add(count),
        })),
        Ok(false) => Ok(None),
        Err(e) => {
            // (a walk over the VMO's mappings refused it: the kernel waits for its end, lending the walker its priority, and makes the call again,
            // OD284; nothing has changed)
            if e == kcore::aspace::VmoError::Busy {
                let _ = f.vmos.busy_for_call(id.id);
            }
            Err(range_status(e))
        }
    }
}

/// V1 (INVARIANTS): a process of another job than the VMO's holds its mapping on the promise that touching it never ends it; taking pages from
/// under such a mapping would break that when a touch past a new end, or of a page of a RESERVE VMO that goes, is a fault. An ordinary
/// VMO that is only decommitted is paid for whole and keeps its charge (its pages read as zeros and fault in again), so the promise holds without
/// the check (OD192), and a pager's VMO that is only decommitted makes the next touch a request to the pager, charged to nobody (OD234). A pager's VMO
/// is never resized (STR22: it has the largest size for its whole life, so `resizing` is never true for one, and OD248's exemption of its resize is gone). The holder's
/// own job may take pages back; a stranger's mapping stops the call. A frame of its own (KT13).
#[inline(never)]
fn range_strangers(
    procs: &dyn crate::Procs,
    vmos: &mut Vmos,
    id: kcore::aspace::VmoRef,
    (first, count): (u64, u64),
    resizing: bool,
) -> Result<(), Status> {
    let vmo_job = vmos.job_of(id.id).ok_or(Status::BadHandle)?;
    // (OD234, T317: a pager's VMO may be decommitted under a stranger's mapping: the next touch of a page is a request to the pager, charged to nobody; a resize is no pager's)
    if resizing || (!vmos.is_pager(id.id) && vmos.is_tracked(id.id)) {
        return stranger_verdict(procs, vmos, id, (first, count), (vmo_job, false));
    }
    Ok(())
}

/// The V1 check of strangers' mappings as a bounded look (KW1, ASF1, OD291: `Vmos::strangers_check`): `BadState` when a process of another job than
/// `job` maps pages of the window; **a refusal (the look's need) when the look's budget ended** (nothing has changed: the look is kept in the VMO's family and the call made
/// again goes on from it, as a call that a walk held off is). The family's small cases are answered in the one look.
pub(crate) fn stranger_verdict(
    procs: &dyn crate::Procs,
    vmos: &mut Vmos,
    id: kcore::aspace::VmoRef,
    (first, pages): (u64, u64),
    (job, plain): (JobId, bool),
) -> Result<(), Status> {
    let key = kcore::aspace::StrangerKey {
        id,
        first,
        pages,
        job,
        plain,
    };
    // (P5, OMM3: each owner's job from its process's header, an epoch read with no lock, inside the family's lock: a pin is no lock and is in no order. A
    // process gone meanwhile maps nothing now, PT2: skipped)
    match vmos.strangers_check(&key, &|o| procs.job_of(o)) {
        kcore::aspace::Strangers::Found => Err(Status::BadState),
        kcore::aspace::Strangers::Clear => Ok(()),
        kcore::aspace::Strangers::More => Err(crate::refuse()),
        kcore::aspace::Strangers::NoRoom => Err(Status::NoMemory),
    }
}

/// STR24: the V4 look of a cut of a file's content size (`vmo_set_content_size` to fewer bytes): a mapping of the VMO itself by a process of another job refuses it, BAD_STATE, and nothing has changed; a mapping
/// made through a File does not (`StrangerKey::plain`: V4 does not hold a file's cut off for what a File shows, whose touch past the new end is the file's fault). **The bounded look of every other check**
/// (`stranger_verdict`: a refusal that is the look's need when its budget ends, and the call is made again). Nothing to look at, for a VMO no File was made from, a pager's file and a cut that takes no
/// page: `Ok`. Called in the section that begins the cut, under the family's lock, so no mapping is made between the look and the new length. A frame of its own (KT13).
#[inline(never)]
pub fn cut_strangers(
    procs: &dyn crate::Procs,
    vmos: &mut Vmos,
    id: kcore::aspace::VmoRef,
    bytes: u64,
) -> Result<(), Status> {
    let Some(window) = vmos.cut_window(id.id, bytes) else {
        return Ok(());
    };
    let job = vmos.job_of(id.id).ok_or(Status::BadHandle)?;
    stranger_verdict(procs, vmos, id, window, (job, true))
}

/// One batch of a chunked decommit or shrink, in the three parts the kernel runs under different locks (T207 PR 3d): `vmo_range_take` (A: the frames
/// leave the VMO's index and are counted as detached), `vmo_range_unmap_owner` for each process that maps the span (B: one address space at a time),
/// `vmo_range_finish` (C: every hart drops its translations, then the frames are freed and credited).
pub struct RangeBatch {
    frames: [kcore::frame::Pfn; kcore::aspace::RANGE_STEP],
    lo: u64,
    next: u64,
    n: usize,
    /// The step took the last pages of the range.
    pub done: bool,
    err: Option<kcore::aspace::VmoError>,
    /// The walk over the spaces that map the batch's span (T335 A, `kcore::mapwalk`), begun in the hold that took the frames: a mapping made later
    /// cannot reach a detached frame.
    walk: MapperWalk,
    cleared: u64,
    /// What the step's credit needs of the family, planned a slice at a time before the frames are taken (VID4, the plan/apply split): empty for the next step once the
    /// frames are taken.
    /// (Empty, or one: made only for a step that needs one, `Vmos::range_needs_plan`; on the heap because it is too big for the frames that hold a batch, KT13.)
    plan: Vec<kcore::aspace::StepPlan>,
}

impl RangeBatch {
    /// An empty batch, for `vmo_range_take` to fill (the caller keeps it in one place: its frames are half a KiB, KT13). A constant, not a
    /// function: nothing builds one in a frame at run time.
    pub const EMPTY: RangeBatch = RangeBatch {
        frames: [0; kcore::aspace::RANGE_STEP],
        lo: 0,
        next: 0,
        n: 0,
        done: false,
        err: None,
        walk: MapperWalk::EMPTY,
        cleared: 0,
        plan: Vec::new(),
    };

    /// The pages the last `vmo_range_take` took out of the VMO's index.
    pub fn pages(&self) -> u64 {
        self.n as u64
    }

    /// Make the batch empty again, in place (as `EMPTY`), **but for the plan**, which a step's slices keep (`vmo_range_take` clears it once the frames are taken).
    fn clear(&mut self) {
        self.frames.fill(0);
        (self.lo, self.next, self.n, self.done, self.err) = (0, 0, 0, false, None);
        (self.walk, self.cleared) = (MapperWalk::EMPTY, 0);
    }
}

/// One slice of a step's plan, in `b`'s plan (made with the first slice): whether the plan is complete. A frame of its own (KT13).
#[inline(never)]
fn range_plan_slice(
    vmos: &mut kcore::aspace::Vmos,
    id: u64,
    b: &mut RangeBatch,
) -> Result<bool, Status> {
    if b.plan.is_empty() {
        b.plan.try_reserve_exact(1).map_err(|_| Status::NoMemory)?;
        b.plan.push(kcore::aspace::StepPlan::EMPTY);
    }
    match b.plan.first_mut() {
        Some(plan) => vmos
            .range_plan(id, b.frames.len(), plan)
            .map_err(range_status),
        None => Err(Status::NoMemory),
    }
}

/// The apply of a step in the section where its plan ended: take the frames and begin the walk of the spaces that map them. A frame of its own (KT13).
#[inline(never)]
fn range_apply<M: PhysMem>(
    c: &mut impl crate::WithMem<M>,
    call: RangeCall,
    b: &mut RangeBatch,
    planned: bool,
) -> Result<(), Status> {
    let f = c.mem_mut().fam(call.id);
    let (vmos, jobs, mm) = (f.vmos, f.jobs, &*f.mm);
    b.clear();
    // (T323: a page whose frame is pinned stays: the pin is another's claim on it)
    let st = vmos
        .range_step_planned(
            jobs,
            call.id.id,
            &mut b.frames,
            &|p, own| mm.db.pins(p).is_some_and(|n| n > own),
            b.plan.first().filter(|_| planned),
        )
        .map_err(range_status);
    if let Some(plan) = b.plan.first_mut() {
        plan.clear();
    }
    let st = st?;
    (b.lo, b.next, b.n, b.done, b.err) = (st.lo, st.next, st.n, st.done, st.err);
    begin_walk(vmos, call.id.id, b);
    Ok(())
}

/// The batch's walk over the spaces that map its span. A frame of its own (KT13).
#[inline(never)]
fn begin_walk(vmos: &kcore::aspace::Vmos, id: u64, b: &mut RangeBatch) {
    b.walk = MapperWalk::new(vmos, id, b.lo, b.next.saturating_sub(b.lo));
}

/// A: take the next batch out of the VMO's index into `b` (whatever it held before is replaced). Needs the memory locks only. **`Ok(false)`: the plan of the step's credit
/// (what a RESERVE VMO that inherits needs of the family) spent its section's budget** and nothing was taken: the caller lets go of its locks, passes a switch point and calls
/// again with the same `b` (VID4, the plan/apply split); `Ok(true)`: the frames are taken, in the section where the plan ended, with no climb.
pub fn vmo_range_take<M: PhysMem>(
    c: &mut impl crate::WithMem<M>,
    call: RangeCall,
    b: &mut RangeBatch,
) -> Result<bool, Status> {
    let vmos = &mut *c.mem_mut().fam(call.id).vmos;
    // (a step that credits by what the chain above shows has a plan, made a slice at a time; the memory for it comes with the first)
    let planned = vmos.range_needs_plan(call.id.id);
    if planned && !range_plan_slice(vmos, call.id.id, b)? {
        return Ok(false);
    }
    range_apply(c, call, b, planned)?;
    Ok(true)
}

/// The next step of the batch's walk: a space (and node) that maps some of the batch's span, in the VMO or a node below it; `NotYet` (the step's budget
/// is spent: the caller lets go, passes a switch point and asks again, KW1); or `Done`.
pub fn vmo_range_next_owner<M: PhysMem>(
    c: &mut impl crate::WithMem<M>,
    call: RangeCall,
    batch: &mut RangeBatch,
) -> WalkStep {
    batch.walk.next(c.mem_mut().fam(call.id).vmos)
}

/// B: clear the batch's span in the address space of process `visit.owner` (the caller holds it, and no other), in the node the visit names.
pub fn vmo_range_unmap_owner<M: PhysMem, X: Machine>(
    c: &mut impl AsCall<M, X>,
    n: usize,
    batch: &mut RangeBatch,
    visit: Visit,
) {
    let c = &mut c.call();
    let (first, count) = visit.span();
    // (the translations go from every hart before the locks drop (SMP5): a sibling that faults the page in meanwhile must not leave another hart
    // writing the frame this clear took away)
    let cleared = visit_in(
        (c.procs, &mut *c.spaces),
        &mut *c.mem,
        &mut *c.machine,
        (&visit, Shoot::Call(n)),
        |a, mm| a.unmap_vmo_pages(mm, visit.node, first, count),
    );
    batch.cleared = batch.cleared.saturating_add(cleared);
}

/// `vmo_range_unmap_owner` over the parts of a visit with no `PCtx` (the kernel's, which takes no object lock: OSP5 item 3).
pub fn vmo_range_unmap_in<O: crate::Owners + ?Sized, M: PhysMem, X: Machine>(
    (owners, spaces): (&O, &mut crate::Spaces),
    mem: &mut dyn MemAccess<M>,
    machine: &mut X,
    (n, batch): (usize, &mut RangeBatch),
    visit: Visit,
) {
    let (first, count) = visit.span();
    let cleared = visit_in(
        (owners, spaces),
        mem,
        machine,
        (&visit, Shoot::Call(n)),
        |a, mm| a.unmap_vmo_pages(mm, visit.node, first, count),
    );
    batch.cleared = batch.cleared.saturating_add(cleared);
}

/// B whole: every space the batch's walk visits, one after another (the host tests, where nothing runs between the visits). A frame of its own (KT13).
#[inline(never)]
pub fn vmo_range_unmap_all<M: PhysMem, X: Machine>(
    c: &mut impl AsCall<M, X>,
    n: usize,
    call: RangeCall,
    batch: &mut RangeBatch,
) {
    let c = &mut c.call();
    loop {
        match vmo_range_next_owner(c, call, batch) {
            WalkStep::Visit(v) => vmo_range_unmap_owner(c, n, batch, v),
            WalkStep::NotYet => {}
            WalkStep::Done => break,
        }
    }
}

/// How a visit's apply has the harts that ran the space drop what they cached.
#[derive(Debug, Clone, Copy)]
pub enum Shoot {
    /// For call `n` (`Machine::shootdown_of_call`).
    Call(usize),
    /// For the kernel's own sweeps (`Machine::shootdown_of`).
    Sweep,
}

/// One visit of a `MapperWalk` (T335 A): `apply` changes process `visit.owner`'s space (the caller holds its `AS` lock and no other, then the family's
/// lock), and when it says it changed something (a non-zero answer), every hart that ran the space drops what it cached before the locks go (TLB2:
/// by the space's `ran_on` read after the change). A process that is gone holds its own frame references, which its teardown drops: nothing to do.
pub fn visit_owner<M: PhysMem, X: Machine>(
    c: &mut PCtx<'_, M, X>,
    visit: &Visit,
    shoot: Shoot,
    apply: impl FnOnce(&mut AddressSpace, &mut Mm<M>) -> u64,
) -> u64 {
    visit_in(
        (c.procs, &mut *c.spaces),
        &mut *c.mem,
        &mut *c.machine,
        (visit, shoot),
        apply,
    )
}

/// `visit_owner` over the parts of a context (the pager calls' walks and the kernel's visits, which take no object lock, have no `PCtx`:
/// `crate::walks::walk_visit`, `vmo_range_unmap_in`). `owners` says whether the owner is still in the table, asked once its `AS` lock is held
/// (INVARIANTS PT2: a teardown takes the space after the remove, so a process found then has its space untouched by the teardown until the lock
/// goes); `spaces` names the owner's space when the caller found it (a share of its cell).
pub fn visit_in<O: crate::Owners + ?Sized, M: PhysMem, X: Machine>(
    (owners, spaces): (&O, &mut crate::Spaces),
    mem: &mut dyn MemAccess<M>,
    machine: &mut X,
    (visit, shoot): (&Visit, Shoot),
    apply: impl FnOnce(&mut AddressSpace, &mut Mm<M>) -> u64,
) -> u64 {
    // (`fam` checks the uid: a node that went, or whose place was made again, opens the void, whose section has no family to publish frame operations to
    // (`kernel::vmofam::frames_moved`). `apply` then frees no frame: it acts on the regions that map `visit.node`, compared as a `VmoRef`, and a region
    // holds a reference on its VMO, so there is none for a node that is not the live one; the walk (`MapperWalk::in_node`) does not offer a node whose uid
    // is not its place's either)
    let node = visit.node;
    visit_with(
        (owners, spaces),
        mem,
        machine,
        (visit, shoot),
        |space, mem| {
            let mm = mem.fam(node).mm;
            apply(space, mm)
        },
    )
}

/// [`visit_in`] for a change that needs the memory's families as well as the frames (which updates the VMO's list of mappings as it changes the regions):
/// `apply` gets the memory itself, with this space's `AS` lock held and no other, and takes the families' locks as it needs them.
pub fn visit_with<O: crate::Owners + ?Sized, M: PhysMem, X: Machine>(
    (owners, spaces): (&O, &mut crate::Spaces),
    mem: &mut dyn MemAccess<M>,
    machine: &mut X,
    (visit, shoot): (&Visit, Shoot),
    apply: impl FnOnce(&mut AddressSpace, &mut dyn MemAccess<M>) -> u64,
) -> u64 {
    if !spaces.holds(visit.owner) {
        return 0;
    }
    // (the owner's space before the family: `AS` comes before the memory locks, OSP4 part 2)
    spaces.hold_before(mem);
    if !owners.present(visit.owner) {
        return 0;
    }
    let (cell, space) = spaces.parts(visit.owner);
    let changed = apply(space, mem);
    if changed != 0 {
        match shoot {
            Shoot::Call(n) => machine.shootdown_of_call((cell, space), n),
            Shoot::Sweep => machine.shootdown_of((cell, space)),
        }
    }
    changed
}

/// C: the VMO gives the frames back (B shot the translations down in each section, so no hart caches one: TLB2). Returns
/// the status the take stopped with, if any.
pub fn vmo_range_finish<M: PhysMem>(
    c: &mut impl crate::WithMem<M>,
    n: usize,
    call: RangeCall,
    batch: &mut RangeBatch,
) -> Result<bool, Status> {
    let _ = n;
    let f = c.mem_mut().fam(call.id);
    let got = batch.frames.get(..batch.n).unwrap_or(&[]);
    f.vmos.range_free(f.mm, got);
    match batch.err {
        Some(e) => Err(range_status(e)),
        None => Ok(batch.done),
    }
}

/// `vmo_range_take` until the plan is done, the section ended between slices (the host's). A frame of its own (KT13).
#[inline(never)]
fn take_sliced<M: PhysMem>(
    c: &mut impl crate::WithMem<M>,
    call: RangeCall,
    batch: &mut RangeBatch,
) -> Result<(), Status> {
    while !vmo_range_take(c, call, batch)? {
        c.mem_mut().end();
    }
    Ok(())
}

/// One whole step (the host tests, where nothing runs between its parts).
pub fn vmo_range_step<M: PhysMem, X: Machine>(
    c: &mut impl AsCall<M, X>,
    n: usize,
    call: RangeCall,
) -> Result<bool, Status> {
    let mut batch = RangeBatch::EMPTY;
    step_in(c, n, call, &mut batch)
}

/// The parts of `vmo_range_step` on the caller's batch (the batch and the rest sit in frames of their own, KT13).
#[inline(never)]
fn step_in<M: PhysMem, X: Machine>(
    c: &mut impl AsCall<M, X>,
    n: usize,
    call: RangeCall,
    batch: &mut RangeBatch,
) -> Result<bool, Status> {
    let c = &mut c.call();
    // (the plan is sliced as the kernel's is: the section ends between slices)
    take_sliced(c, call, batch)?;
    vmo_range_unmap_all(c, n, call, batch);
    vmo_range_finish(c, n, call, batch)
}

/// `vmo_decommit` / `vmo_set_size` without a switch point between the steps (the host tests, where nothing else runs).
#[inline(never)] // (KT13: its batch and cursors would otherwise sit in the frame of `proc_call`, and so on the stack of every call)
fn vmo_range_all<M: PhysMem, X: Machine>(
    c: &mut impl AsCall<M, X>,
    n: usize,
    a: [u64; 6],
) -> Reply {
    let c = &mut c.call();
    let call = match vmo_range_begin(c, n, a) {
        Ok(Some(call)) => call,
        Ok(None) => return Ok((None, None)),
        Err(s) => return Err(e(s)),
    };
    let r = loop {
        match vmo_range_step(c, n, call) {
            Ok(true) => break Ok(()),
            Ok(false) => {}
            Err(s) => break Err(s),
        }
    };
    let f = c.mem.fam(call.id);
    let kept = f.vmos.range_end(f.mm, f.jobs, call.id.id, r.is_ok());
    // (T317: a pager's VMO kept its dirty pages: the rest went, and the call says BAD_STATE)
    let r = match r {
        Ok(()) if kept => Err(Status::BadState),
        r => r,
    };
    r.map(|()| (None, None)).map_err(e)
}

/// An unmap in chunks that `process_unmap_begin` started: the regions of `[start, end)` of process `tpid` are dying until the steps have taken them.
#[derive(Debug, Clone, Copy)]
pub struct UnmapCall {
    pub tpid: u64,
    pub start: u64,
    pub end: u64,
    /// The operation the call runs as (`AddressSpace::op_begin`, NR5): its regions carry the token, and a call refused for them waits for the operation's end
    /// (`space_op_end`).
    pub token: u32,
}

/// Mappings one unmap step clears at most, and the page-table entries it may look at (T207 PR 3b).
pub const UNMAP_STEP_PTES: u64 = 64;

/// The process a call on `a0` (a process handle with MAP_INTO) acts on: its id. A frame of its own (KT13).
fn map_target(
    objs: &kcore::ipc::Kobjs,
    handles: Option<&klock::htcell::HtCell>,
    a0: u64,
) -> Result<u64, Status> {
    target_with(objs, handles, a0, ProcessRights::MAP_INTO)
}

/// The process the caller's handle `a0` names, which must carry `rights`: its id. A frame of its own (KT13).
#[inline(never)]
fn target_with(
    objs: &kcore::ipc::Kobjs,
    handles: Option<&klock::htcell::HtCell>,
    a0: u64,
    rights: impl Into<Need<kind::Process>>,
) -> Result<u64, Status> {
    let caller = handles.ok_or(Status::BadState)?;
    let (_, tpid, _, _) = ipc::process_of(objs, caller, Handle(a0), rights)?;
    Ok(tpid)
}

/// Is process `tpid` in the table, its space one the section names, and not ending (P3, OMM3: its cell's `ending()`, read with no lock; a kill or an exit marks
/// it before anything of the teardown)? BAD_STATE otherwise: a target that is gone or ending leaves its regions to its teardown. **Asked with the target's `AS`
/// held** (P13, OMM3: the teardown takes the process out of the table, then takes its `AS` to count what it pays back; a presence seen under the hold is one the
/// teardown has not counted yet, and it counts what this section leaves): the section's spaces are taken here if they are not held (`mem`'s section ended
/// first). A frame of its own (KT13).
#[inline(never)]
fn target_live<M: PhysMem>(
    procs: &dyn crate::Procs,
    spaces: &crate::Spaces,
    mem: &mut dyn MemAccess<M>,
    tpid: u64,
) -> Result<(), Status> {
    if !spaces.holds(tpid) {
        return Err(Status::BadState);
    }
    spaces.hold_before(mem);
    if !procs.present(tpid) || spaces.ending(tpid).is_none_or(|e| e != 0) {
        return Err(Status::BadState);
    }
    Ok(())
}

/// Is process `tpid` still in the table, asked **with its `AS` held** (as [`target_live`], for a step that runs to its end whatever the target's state: an end step,
/// an undo, an abort)? False when the section does not name its space. A frame of its own (KT13).
#[inline(never)]
fn target_present<M: PhysMem>(
    procs: &dyn crate::Procs,
    spaces: &crate::Spaces,
    mem: &mut dyn MemAccess<M>,
    tpid: u64,
) -> bool {
    if !spaces.holds(tpid) {
        return false;
    }
    spaces.hold_before(mem);
    procs.present(tpid)
}

/// The target of an unmap or a protect, before its regions change: its space takes its job's region limit (PL8), and a process that is ending is
/// BAD_STATE. A frame of its own (KT13).
#[inline(never)]
fn ready_target(
    procs: &dyn crate::Procs,
    spaces: &mut crate::Spaces,
    jobs: &mut dyn JobsAt,
    tpid: u64,
) -> Result<(), Status> {
    let job = procs.job_of(tpid).ok_or(Status::BadState)?;
    if !spaces.holds(tpid) {
        return Err(Status::BadState);
    }
    spaces
        .get_mut(tpid)
        .set_region_limit(jobs.at(|j| j.region_limit(job)));
    // (the space is held now: `get_mut` took it)
    if !procs.present(tpid) || spaces.ending(tpid).is_none_or(|e| e != 0) {
        return Err(Status::BadState);
    }
    Ok(())
}

/// The marking of `[start, start + len)` dying (`process_unmap`'s range form), the records of the halves a split makes charged before anything changes
/// (T297); nothing changes on an error. A frame of its own (KT13).
#[inline(never)]
fn unmap_range_begin<M: PhysMem>(
    aspace: &mut AddressSpace,
    mem: &mut dyn MemAccess<M>,
    start: u64,
    (len, token): (u64, u32),
) -> Result<(), kcore::aspace::RegionError> {
    let splits = aspace.splits_for(start, len);
    aspace.reserve_regions(mem.ledger(), splits)?;
    if let Err(x) = aspace.unmap_begin_op_in(mem, start, len, token) {
        aspace.settle_regions(mem.ledger());
        return Err(x);
    }
    Ok(())
}

/// The status of a refusal of the regions of an unmap, and the need a call held off posts (NR5).
fn unmap_status(x: kcore::aspace::RegionError) -> Status {
    match x {
        kcore::aspace::RegionError::TooMany => Status::NoMemory,
        kcore::aspace::RegionError::Quota => Status::Quota,
        // (the caller posted the need: the kernel makes the call again after the holder's end)
        kcore::aspace::RegionError::Held => crate::refuse(),
        _ => Status::InvalidArgs,
    }
}

/// `process_unmap`, first part: resolve and check the arguments, split the regions at the edges and mark the ones inside dying. Every failure is
/// here, before the first page goes.
pub fn process_unmap_begin<M: PhysMem, X: Machine>(
    c: &mut impl AsCall<M, X>,
    a: [u64; 6],
) -> Result<UnmapCall, Status> {
    let c = &mut c.call();
    // (a section of its own: what an earlier one of the call left open is let go, as the kernel's new session holds nothing; OSP4 part 2)
    c.end();
    let tpid = map_target(&c.objs, c.handles, a[0])?;
    ready_target(c.procs, c.spaces, c.mem.ledger(), tpid)?;
    let me = c.machine.current_tid();
    let CallCtx {
        mem,
        spaces,
        machine,
        ..
    } = c;
    let space = spaces.get_mut(tpid);
    // length 0: the region that starts at `vaddr`, whole (the original call). Otherwise (MM7) every page of `[vaddr, vaddr + length)`:
    // holes are fine, regions are split at the edges.
    if a[2] == 0 {
        if whole_region_in_stack_arena(space, a[1]) {
            return Err(Status::InvalidArgs);
        }
    } else if !in_user_range(a[1], a[2]) || in_stack_arena(a[1], a[2]) {
        return Err(Status::InvalidArgs);
    }
    match unmap_op(space, mem, (a[1], a[2]), me) {
        Ok((end, token)) => Ok(UnmapCall {
            tpid,
            start: a[1],
            end,
            token,
        }),
        Err((status, held_by)) => {
            if let Some(t) = held_by {
                machine.held_off(tpid, t);
            }
            Err(status)
        }
    }
}

/// What a refused call of the space's operations answers: its status, and the operation that held its range when that was the reason (the need to post).
type Refusal = (Status, Option<u32>);

/// The unmap's operation and its marks (NR5): the call is an operation of the space from here, its record made room for and charged first, so that nothing has
/// changed when there is none; `(end, token)`. A frame of its own (KT13).
#[inline(never)]
fn unmap_op<M: PhysMem>(
    space: &mut AddressSpace,
    mem: &mut dyn MemAccess<M>,
    (start, len): (u64, u64),
    me: Tid,
) -> Result<(u64, u32), Refusal> {
    // (an unmap never fails for want of a record; see `AddressSpace::op_begin_unmap`)
    let token = space.op_begin_unmap(me).map_err(|x| {
        (
            unmap_status(x),
            (x == kcore::aspace::RegionError::Held).then_some(space.refused_by()),
        )
    })?;
    let begun = if len == 0 {
        space.unmap_region_begin_op(start, token)
    } else {
        unmap_range_begin(space, mem, start, (len, token)).map(|()| start.saturating_add(len))
    };
    match begun {
        Ok(end) => Ok((end, token)),
        Err(x) => {
            let held_by = space.refused_by();
            space.op_cancel(token);
            Err((
                unmap_status(x),
                (x == kcore::aspace::RegionError::Held).then_some(held_by),
            ))
        }
    }
}

/// One step of the unmap: clear a batch of mappings, have every hart drop its translations, then give back the references of the regions that
/// went (a VMO's last frees its frames: only after the shootdown, TLB2, as the step lets each family's lock and the frame database's go as it
/// moves on), and say whether the call is done. A target that is gone or ending leaves its dying regions to its teardown.
pub fn process_unmap_step<M: PhysMem, X: Machine>(
    c: &mut impl AsCall<M, X>,
    call: UnmapCall,
) -> Result<bool, Status> {
    let c = &mut c.call();
    // (a section of its own: what an earlier one of the call left open is let go, as the kernel's new session holds nothing; OSP4 part 2)
    c.end();
    let CallCtx {
        procs,
        mem,
        machine,
        spaces,
        ..
    } = c;
    target_live(*procs, spaces, &mut **mem, call.tpid)?;
    let (cell, space) = spaces.parts(call.tpid);
    let mut gone = kcore::aspace::Gone::new();
    let (done, cleared) = space.unmap_step_in(
        mem,
        call.start,
        call.end,
        UNMAP_STEP_PTES,
        UNMAP_STEP_PTES.saturating_mul(kcore::aspace::SCAN_PER_PTE),
        &mut gone,
    );
    // other harts may still cache the translations of what was just unmapped (a step that cleared nothing has an empty batch and flushes nothing)
    let _ = cleared;
    machine.shootdown_of((cell, space));
    // (only now the references of the regions that went: a VMO's last frees its frames, which no hart caches a translation to any more, TLB2)
    gone.release(*mem);
    Ok(done)
}

/// How many pages of address space one slice of building or freeing page tables covers (64 leaf tables, 128 MiB): a huge sparse mapping's tables are
/// built and freed in slices with the locks let go between them, so that no section is proportional to what the process mapped (X4, T297).
pub const TABLE_CHUNK_PAGES: u64 = if cfg!(miri) { 512 * 2 } else { 512 * 64 };

/// The call that ran operation `token` on process `tpid`'s space has ended (NR5: an unmap's steps are done or stopped, a replacement's swap or abort has run): the
/// operation ends, so a call that finds its regions marked finds an orphan or nothing and no longer waits, and its record goes. **For a caller with no thread to wake**
/// (the host tests, which have no sleeper): the kernel's calls end it with `user::spaceop::ended`, which wakes the threads the operation held off, in batches with no
/// lock held. A target that is gone has nothing to end.
pub fn process_op_end<M: PhysMem, X: Machine>(c: &mut impl AsCall<M, X>, tpid: u64, token: u32) {
    let c = &mut c.call();
    c.end();
    let CallCtx {
        procs, mem, spaces, ..
    } = c;
    if target_present(*procs, spaces, &mut **mem, tpid) {
        let space = spaces.get_mut(tpid);
        space.op_end(token);
        space.op_release(token);
    }
}

/// The end of the unmap, one slice at a time: the page tables of the range that hold nothing and that no region needs are freed and credited to the
/// process's job (T297: a region's tables are built and charged when it is mapped, and stay while a region needs them, a mapping that was split
/// keeping the tables of what stays). `cursor` starts at `call.start`; the range is done when it reaches `call.end` (returns true). The records of
/// regions that went are given back at the first slice. A target that is gone has nothing to credit.
pub fn process_unmap_end_step<M: PhysMem, X: Machine>(
    c: &mut impl AsCall<M, X>,
    call: UnmapCall,
    cursor: &mut u64,
) -> bool {
    let c = &mut c.call();
    let CallCtx {
        procs,
        machine,
        mem,
        spaces,
        ..
    } = c;
    // (the target's space before the ledger and the frames: `AS` comes first, OSP4 part 2; its presence asked under the hold, P13)
    if !target_present(*procs, spaces, &mut **mem, call.tpid) {
        return true;
    }
    let Some(job) = procs.job_of(call.tpid) else {
        return true;
    };
    let (jobs, mm) = mem.jobs_mm();
    let (cell, space) = spaces.parts(call.tpid);
    if *cursor <= call.start {
        space.settle_regions(jobs);
    }
    let from = (*cursor).max(call.start);
    let left = call.end.saturating_sub(from) / 4096;
    let take = left.min(TABLE_CHUNK_PAGES);
    // (TLB2: a table's frame can be reused at once, so no hart's walk may still reach it: the flush is made before the frame operation ends)
    space.release_tables_flushed(mm, jobs, job, (from, take), |a| {
        machine.shootdown_batch(cell, &a.take_batch(), true);
    });
    *cursor = from.saturating_add(take.saturating_mul(4096));
    *cursor >= call.end
}

/// `process_unmap_end_step` run to the end (the host tests, and a call that has no switch point to take).
pub fn process_unmap_end<M: PhysMem, X: Machine>(c: &mut impl AsCall<M, X>, call: UnmapCall) {
    let c = &mut c.call();
    let mut cursor = call.start;
    while !process_unmap_end_step(c, call, &mut cursor) {}
}

/// A mapping whose page tables are built in slices before the mapping is made (`tables_prepare`, `tables_step`, `tables_undo_step`).
#[derive(Clone, Copy)]
pub struct TablePlan {
    pub tpid: u64,
    pub job: JobId,
    pub start: u64,
    pub pages: u64,
    /// Pages from `start` whose tables are built.
    pub done: u64,
    /// For an ANYWHERE mapping: where it was placed (the call now names the address).
    pub placed: Option<u64>,
    /// The target space's `prune_gen` when the slices were last known to be whole: a table freed since (by an unmap or the undo of another plan, while
    /// the lock was let go) may have been one of this plan's.
    pub gen: u32,
    /// For a mapping of a LARGE VMO (T318): where block leaves go, so that the slices build no level-0 table under them.
    pub geo: Option<kcore::aspace::LargeGeo>,
    /// The latest free of tables (`AddressSpace::prune_gen`) whose range the slices have been built again for (T372): the frees since, up to `gen`, are the
    /// ones still to be answered, each from the space's ring (`pruned_range`), so the plan holds no list of its own. Equal to `gen` when nothing is pending.
    pub redo: u32,
    /// The page number the build again of the free `redo + 1` has reached (0: it has not begun).
    pub redo_at: u32,
}

/// What `tables_current` found of a plan's tables in the section that makes the mapping.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PlanCheck {
    /// Whole, and the ones the call needs: make the mapping.
    Whole,
    /// A table in the plan's range may have been freed since the last slice: `tables_step` again builds what is missing (only the slices the frees name,
    /// or all of them if more frees came than the space remembers), then the check is made again. Nothing is given back.
    Redo,
    /// The call's handles or the region it maps are no longer what the plan was made for: the slices go back (`tables_undo_step`) and the call starts again.
    Replan,
}

/// `tables_prepare` for `process_clone_region`: the plan if the region is large and the call will get as far as mapping it. A frame of its own (KT13).
#[inline(never)]
fn clone_plan<M: PhysMem, X: Machine>(
    c: &mut CallCtx<'_, M, X>,
    a: &[u64; 6],
    snapshot: bool,
) -> Option<TablePlan> {
    match clone_shape(c, a, snapshot) {
        Ok(cl) if cl.region.pages > TABLE_CHUNK_PAGES => Some(TablePlan {
            tpid: cl.tpid,
            job: cl.target_job,
            start: cl.vaddr,
            pages: cl.region.pages,
            done: 0,
            placed: None,
            gen: 0,
            redo: 0,
            redo_at: 0,
            geo: fam_large_geo(
                &mut *c.mem,
                cl.region.vmo,
                cl.vaddr,
                cl.region.pages,
                cl.region.vmo_page,
            ),
        }),
        _ => None,
    }
}

/// Whether `process_map` or `process_clone_region` (`n`, with arguments `a`) maps more than `TABLE_CHUNK_PAGES` pages, so that its page tables are built
/// in slices: the plan, and for an ANYWHERE mapping `a` is rewritten to name the place chosen. `None`: a small call, or one that will be refused (the
/// call itself says why). Changes nothing else.
#[allow(clippy::arithmetic_side_effects)] // INVARIANT: the lengths were checked against the user limit by the checks run here
#[inline(never)]
pub fn tables_prepare<M: PhysMem, X: Machine>(
    c: &mut impl AsCall<M, X>,
    n: usize,
    a: &mut [u64; 6],
) -> Result<Option<TablePlan>, Status> {
    let c = &mut c.call();
    // (a section of its own: what an earlier one of the call left open is let go, as the kernel's new session holds nothing; OSP4 part 2)
    c.end();
    if n == nr::PROCESS_CLONE_REGION {
        let snapshot = a[3] == abi::clone_mode::SNAPSHOT;
        if (a[3] != abi::clone_mode::SHARE && !snapshot) || !a[2].is_multiple_of(4096) {
            return Ok(None);
        }
        return Ok(clone_plan(c, a, snapshot));
    }
    if n != nr::PROCESS_MAP {
        return Ok(None);
    }
    map_plan_held(c, a)?;
    map_plan(c, a)
}

/// `tables_prepare` for `process_map`. A frame of its own (KT13).
#[allow(clippy::arithmetic_side_effects)] // INVARIANT: as `tables_prepare`
#[inline(never)]
fn map_plan<M: PhysMem, X: Machine>(
    c: &mut CallCtx<'_, M, X>,
    a: &mut [u64; 6],
) -> Result<Option<TablePlan>, Status> {
    let Some((tpid, anywhere, large)) = map_plan_check(c, a) else {
        return Ok(None);
    };
    let pages = a[4] / 4096;
    if pages <= TABLE_CHUNK_PAGES {
        return Ok(None);
    }
    let CallCtx {
        procs,
        machine,
        spaces,
        ..
    } = c;
    let target_job = procs.job_of(tpid).ok_or(Status::BadState)?;
    let start = if anywhere {
        map_place(
            spaces.get(tpid),
            &mut **machine,
            a[4],
            large.then_some(a[3] / 4096),
        )?
    } else {
        a[2]
    };
    if anywhere {
        a[2] = start;
        a[5] &= !abi::map_flags::ANYWHERE;
    }
    Ok(Some(TablePlan {
        tpid,
        job: target_job,
        start,
        pages,
        done: 0,
        placed: anywhere.then_some(start),
        gen: 0,
        redo: 0,
        redo_at: 0,
        geo: large.then_some(kcore::aspace::LargeGeo::new(start, pages, a[3] / 4096)),
    }))
}

/// `map_plan`'s checks: the target process and whether the mapping goes anywhere, or `None` for a mapping that is not planned (the ordinary
/// call refuses it, or makes it). A frame of its own (KT13).
#[inline(never)]
fn map_plan_check<M: PhysMem, X: Machine>(
    c: &mut CallCtx<'_, M, X>,
    a: &[u64; 6],
) -> Option<(u64, bool, bool)> {
    let (tpid, vid, _, _, koid) = map_handles(&c.objs, (c.handles, c.job), a).ok()?;
    ready_target(c.procs, c.spaces, c.mem.ledger(), tpid).ok()?;
    let vmos = c.mem.fam(vid).vmos;
    let (anywhere, _) = map_flags(vmos, vid, koid.file, a).ok()?;
    Some((tpid, anywhere, vmos.is_large(vid.id)))
}

/// **A stranger's mapping of a VMO a range call holds waits for the call before any table is built** (NR2), as `map_admit` would after: for a mapping that is planned
/// (more than `TABLE_CHUNK_PAGES`), the need is posted and the kernel makes the call again once the hold has ended. The late check stays: a hold that began in a later
/// section is met there, the tables undone and built again. A frame of its own (KT13).
#[inline(never)]
fn map_plan_held<M: PhysMem, X: Machine>(
    c: &mut CallCtx<'_, M, X>,
    a: &[u64; 6],
) -> Result<(), Status> {
    if a[4] / 4096 <= TABLE_CHUNK_PAGES {
        return Ok(());
    }
    let Ok((tpid, vid, _, _, _)) = map_handles(&c.objs, (c.handles, c.job), a) else {
        return Ok(());
    };
    let Some(tjob) = c.procs.job_of(tpid) else {
        return Ok(());
    };
    let vmos = c.mem.fam(vid).vmos;
    let held = vmos.job_of(vid.id) != Some(tjob) && vmos.busy_for_call(vid.id);
    // (the section is let go before the plan's own look takes the handle table again: `OBJ` comes before `VMO`)
    c.end();
    if held {
        return Err(crate::refuse());
    }
    Ok(())
}

/// Build the next slice of `plan`'s page tables (charged to its job as they are built): whether all are built. `Err`: the job's limit (QUOTA), the machine's
/// (NO_MEMORY), or the target is gone; the caller undoes what is built with `tables_undo_step`.
#[allow(clippy::arithmetic_side_effects)] // INVARIANT: done <= pages, and the range was checked against the user limit
pub fn tables_step<M: PhysMem, X: Machine>(
    c: &mut impl AsCall<M, X>,
    plan: &mut TablePlan,
) -> Result<bool, Status> {
    let c = &mut c.call();
    // (a section of its own: what an earlier one of the call left open is let go, as the kernel's new session holds nothing; OSP4 part 2)
    c.end();
    let CallCtx {
        procs, mem, spaces, ..
    } = c;
    // (the target's space before the ledger and the frames: `AS` comes first; the target live under the hold, P13)
    target_live(*procs, spaces, &mut **mem, plan.tpid)?;
    let space = spaces.get_mut(plan.tpid);
    let (jobs, mm) = mem.jobs_mm();
    // (a table freed since the last slice, by an unmap or another plan's undo while the lock was let go, may be one built here: the space's ring of frees
    // says which ranges, and those are built again, one slice a step, before the slices go on, T372. The plan keeps no list: the frees it has still to answer
    // are the ones since `plan.redo`, which the ring holds while there are no more than `PRUNE_RING` of them; if more came (other threads freed that many
    // tables meanwhile, which is progress), or nothing was built yet, the plan begins again from 0)
    let now = space.prune_gen();
    if now != plan.gen {
        if plan.done == 0 || now.wrapping_sub(plan.redo) as usize > kcore::aspace::PRUNE_RING {
            plan.done = 0;
            plan.redo = now;
            plan.redo_at = 0;
        }
        plan.gen = now;
    }
    if plan.redo != plan.gen {
        redo_step(space, (mm, jobs), plan)?;
        if plan.redo != plan.gen {
            return Ok(false);
        }
    }
    let take = (plan.pages - plan.done).min(TABLE_CHUNK_PAGES);
    if take > 0 {
        space
            .reserve_tables_geo(
                mm,
                jobs,
                plan.job,
                plan.start + plan.done * 4096,
                take,
                plan.geo,
            )
            .map_err(region_status)?;
        plan.done += take;
    }
    Ok(plan.done >= plan.pages)
}

/// Whether the tables a call's earlier sections built (`prebuilt`: the plan's `gen`) may have lost one in `[lo, hi)` since, checked in the section that
/// makes the mapping (the spaces were let go between `tables_current` and it, T372). A frame of its own (KT13).
#[inline(never)]
fn tables_gone(space: &AddressSpace, prebuilt: Option<u32>, (lo, hi): (u64, u64)) -> bool {
    prebuilt.is_some_and(|g| space.pruned_in(g, lo, hi) != Some(false))
}

/// The next slice of what the frees since `plan.redo` have to be built again (a frame of its own, KT13): the frees of the ring that touched nothing built
/// are answered at once, and the first that did gets one slice, or what is left of its range, built.
#[allow(clippy::arithmetic_side_effects)] // INVARIANT: as `tables_step`
#[inline(never)]
fn redo_step<M: PhysMem>(
    space: &mut kcore::aspace::AddressSpace,
    (mm, jobs): (&mut kcore::Mm<M>, &mut dyn JobsAt),
    plan: &mut TablePlan,
) -> Result<(), Status> {
    while plan.redo != plan.gen {
        let (a, b) = space.pruned_range(plan.redo.wrapping_add(1));
        // (only what is built matters: the rest is built after the free, and from `redo_at` on if the free was begun)
        let lo = a.max(plan.start).max(u64::from(plan.redo_at) * 4096);
        let hi = b.min(plan.start + plan.done * 4096);
        if lo >= hi {
            plan.redo = plan.redo.wrapping_add(1);
            plan.redo_at = 0;
            continue;
        }
        let take = ((hi - lo) / 4096).min(TABLE_CHUNK_PAGES);
        space
            .reserve_tables_geo(mm, jobs, plan.job, lo, take, plan.geo)
            .map_err(region_status)?;
        // (a user page number fits 32 bits)
        plan.redo_at = (lo / 4096 + take) as u32;
        return Ok(());
    }
    Ok(())
}

/// Whether the tables `plan` built are all still there and are the ones the final section needs, checked in the section that makes the mapping (`n` and `a`
/// are the call's, as `tables_prepare` was given them). `Redo`: a table in the plan's range may have been freed since (the space's ring of frees says so,
/// `AddressSpace::pruned_in`; a free elsewhere does not count): the caller builds the missing slices (`tables_step`) and asks again. `Replan`: the region a
/// clone maps is not the one planned, or the call's handle no longer names the process the plan built for (closed or replaced while the locks were let go:
/// the section holds the spaces the handles name now, `call_spaces`, and the next plan answers the handle's error): the caller gives the slices back
/// (`tables_undo_step`) and starts the call again. No answer is final: each is another thread's doing, and the caller goes round again (T372).
pub fn tables_current<M: PhysMem, X: Machine>(
    c: &mut impl AsCall<M, X>,
    n: usize,
    a: &[u64; 6],
    plan: &TablePlan,
) -> PlanCheck {
    let c = &mut c.call();
    // (P2, OMM3: the target's presence from the index and its end from its cell, with no lock; the handles resolved again with the caller's lookup)
    if !c.procs.present(plan.tpid) || c.spaces.ending(plan.tpid).is_some_and(|e| e != 0) {
        return PlanCheck::Whole; // (the final section says BadState)
    }
    let now = if n == nr::PROCESS_CLONE_REGION {
        clone_procs(&c.objs, (c.handles, c.job), a).map(|(_, t, _)| t)
    } else {
        map_target(&c.objs, c.handles, a[0])
    };
    if now != Ok(plan.tpid) || !c.spaces.holds(plan.tpid) {
        return PlanCheck::Replan;
    }
    // (a free of tables inside the range since the plan was last whole: at most `PRUNE_RING` records are read)
    if c.spaces.get(plan.tpid).pruned_in(
        plan.gen,
        plan.start,
        plan.start.saturating_add(plan.pages.saturating_mul(4096)),
    ) != Some(false)
    {
        return PlanCheck::Redo;
    }
    // (the space is let go before the checks below take their objects again: OSP4 part 2)
    c.end();
    if n == nr::PROCESS_CLONE_REGION {
        return clone_still_planned(c, a, plan);
    }
    PlanCheck::Whole
}

/// `tables_current` for a clone: the region the clone reads now is the one planned (`Whole`), or it is not (`Replan`); a call that would refuse is `Whole`
/// (the final section answers it). A frame of its own (KT13).
#[inline(never)]
fn clone_still_planned<M: PhysMem, X: Machine>(
    c: &mut CallCtx<'_, M, X>,
    a: &[u64; 6],
    plan: &TablePlan,
) -> PlanCheck {
    let snapshot = a[3] == abi::clone_mode::SNAPSHOT;
    // (an Err is the call's to report; the region read now is the one `clone_do` maps)
    if let Ok(cl) = clone_shape(c, a, snapshot) {
        // (and with the same block leaves: a sibling may have swapped the region for a VMO of the other kind meanwhile, T318)
        let (vmo, page) = (cl.region.vmo, cl.region.vmo_page);
        let same = cl.region.pages == plan.pages
            && cl.vaddr == plan.start
            && fam_large_geo(&mut *c.mem, vmo, cl.vaddr, cl.region.pages, page) == plan.geo;
        return if same {
            PlanCheck::Whole
        } else {
            PlanCheck::Replan
        };
    }
    PlanCheck::Whole
}

/// Undo the last built slice of `plan` (the tables no region needs are freed and credited; the pages of what a concurrent mapping adopted stay with it):
/// whether nothing is left built.
#[allow(clippy::arithmetic_side_effects)] // INVARIANT: done <= pages
pub fn tables_undo_step<M: PhysMem, X: Machine>(
    c: &mut impl AsCall<M, X>,
    plan: &mut TablePlan,
) -> bool {
    let c = &mut c.call();
    // (a section of its own: what an earlier one of the call left open is let go, as the kernel's new session holds nothing; OSP4 part 2)
    c.end();
    if plan.done == 0 {
        return true;
    }
    let CallCtx {
        procs,
        machine,
        mem,
        spaces,
        ..
    } = c;
    // (the target's space before the ledger and the frames: `AS` comes first; its presence asked under the hold, P13)
    let there = target_present(*procs, spaces, &mut **mem, plan.tpid);
    let (jobs, mm) = mem.jobs_mm();
    let rem = plan.done % TABLE_CHUNK_PAGES;
    let take = if rem == 0 { TABLE_CHUNK_PAGES } else { rem };
    plan.done -= take;
    if there {
        // (a target that is gone has its tables credited by its teardown)
        // (TLB2: a hart that touched the range meanwhile may have cached a walk through the tables, and a freed frame is reused at once: the flush is
        // made before the frame operation ends)
        let (cell, space) = spaces.parts(plan.tpid);
        space.release_tables_flushed(
            mm,
            jobs,
            plan.job,
            (plan.start + plan.done * 4096, take),
            |a| {
                machine.shootdown_batch(cell, &a.take_batch(), true);
            },
        );
    }
    plan.done == 0
}

/// `PROCESS_MAP` and `PROCESS_CLONE_REGION` without a switch point between the slices (the host tests).
#[inline(never)]
fn map_all<M: PhysMem, X: Machine>(c: &mut CallCtx<'_, M, X>, n: usize, a: [u64; 6]) -> Reply {
    let mut a = a;
    let planned = tables_prepare(c, n, &mut a);
    // (NR9: the plan's checks (`clone_plan` swallows a stranger look that ran out of budget: the look is kept in the family and goes on in the call itself) may have
    // posted its need; the call's answer must not leave it behind. A refusal's own need, `map_plan_held`'s, is kept)
    if !matches!(&planned, Err(x) if *x == crate::refuse()) {
        c.end();
        c.machine.drop_check_need();
    }
    match planned {
        Err(x) => Err(e(x)),
        Ok(None) => mem_call_in(n, &a, c, None).unwrap_or(Err(e(Status::BadSyscall))),
        // (the kernel's small path found the call large after all: a VMO that grew, or a region that changed, since `map_plan` decided: no slices without a switch point
        // between them, KW1; the mark tells the kernel to plan the call again)
        Ok(Some(_)) if !c.machine.plans_in_call() => {
            c.machine.tables_stale();
            Err(e(Status::BadState))
        }
        Ok(Some(plan)) => map_planned(c, n, &a, plan),
    }
}

/// `map_all` of a large mapping: its tables in slices, then the mapping itself. A frame of its own (KT13).
#[inline(never)]
fn map_planned<M: PhysMem, X: Machine>(
    c: &mut CallCtx<'_, M, X>,
    n: usize,
    a: &[u64; 6],
    mut plan: TablePlan,
) -> Reply {
    build_all(c, &mut plan).map_err(e)?;
    match mem_call_in(n, a, c, Some(plan.gen)).unwrap_or(Err(e(Status::BadSyscall))) {
        Ok((first, second)) => Ok((plan.placed.or(first), second)),
        Err(x) => {
            undo_all(c, &mut plan);
            Err(x)
        }
    }
}

/// Every slice of `plan`'s tables, built; on an error the ones built are given back. A frame of its own (KT13).
#[inline(never)]
fn build_all<M: PhysMem, X: Machine>(
    c: &mut CallCtx<'_, M, X>,
    plan: &mut TablePlan,
) -> Result<(), Status> {
    loop {
        match tables_step(c, plan) {
            Ok(true) => return Ok(()),
            Ok(false) => {}
            Err(x) => {
                undo_all(c, plan);
                return Err(x);
            }
        }
    }
}

/// Every slice of `plan`'s tables built so far, given back. A frame of its own (KT13).
#[inline(never)]
fn undo_all<M: PhysMem, X: Machine>(c: &mut CallCtx<'_, M, X>, plan: &mut TablePlan) {
    while !tables_undo_step(c, plan) {}
}

/// A `process_map` with REPLACE under way (T306): the regions of `[start, end)` of process `tpid` are marked replacing (`process_replace_begin`), their
/// translations are cleared a batch at a time (`process_replace_step`, the cursor), and the swap is made in one section (`process_replace_end`).
#[derive(Debug, Clone, Copy)]
pub struct ReplaceCall {
    pub tpid: u64,
    pub start: u64,
    pub end: u64,
    /// The token of the replacement's mark (`AddressSpace::replace_begin_in`): its end and its abort touch only the regions it marked.
    pub token: u32,
    /// How many dying regions of a killed unmapper it adopted (NR5): the kernel counts them for the suite's positive control.
    pub adopted: u32,
    cursor: u64,
    /// The clearing passes the call has begun, counted where one starts (NR6: the range is reserved, so nothing maps into it while the pass runs and it is made
    /// once: 1 at the end; the suite reads it back through `debug_stat`).
    passes: u32,
}

impl ReplaceCall {
    /// How many clearing passes the call has made (always 1 once it has taken a step: the pass never starts again).
    pub fn passes(&self) -> u32 {
        self.passes
    }
}

/// The status of a refusal of the regions of a replacement.
fn replace_status(x: kcore::aspace::RegionError) -> Status {
    match x {
        kcore::aspace::RegionError::Quota => Status::Quota,
        kcore::aspace::RegionError::TooMany => Status::NoMemory,
        // (a call held off by another call's operation, or by a range another REPLACE reserves: the caller has posted the need and the kernel makes the call again,
        // `process_replace_begin`)
        kcore::aspace::RegionError::Held => crate::refuse(),
        kcore::aspace::RegionError::Wide => Status::TooBig,
        kcore::aspace::RegionError::Sealed => Status::AccessDenied,
        kcore::aspace::RegionError::NoSuchVmo => Status::BadHandle,
        _ => Status::InvalidArgs,
    }
}

/// What a mapping knows of the VMO object whose handle `process_map` was given: its koid (`Region::koid`, T208) and whether it is a view (STR7: the file's maker counts a region made from one).
#[derive(Clone, Copy, Debug)]
struct MapObj {
    koid: u64,
    viewed: bool,
    /// The handle names a File (STR20): `process_map` of it needs MAY_WAIT (STR21).
    file: bool,
}

/// `process_map`'s checks for a REPLACE (every one `process_map` makes, in its order, for a fixed range: T306), in the section that makes them: the
/// target, the VMO, the permissions, the most they may be raised to, and the caller's job. A frame of its own (KT13).
#[allow(clippy::type_complexity)]
#[inline(never)]
fn replace_check<M: PhysMem, X: Machine>(
    c: &mut CallCtx<'_, M, X>,
    a: &[u64; 6],
) -> Result<(u64, kcore::aspace::VmoRef, Perms, Perms, MapObj), Status> {
    let (tpid, vid, max_perms, caller_job, koid) = map_handles(&c.objs, (c.handles, c.job), a)?;
    let perms = replace_admitted(c, a, (tpid, vid, koid.file), caller_job)?;
    let max_perms = map_policy(c, (tpid, vid), (perms, max_perms))?;
    Ok((tpid, vid, perms, max_perms, koid))
}

/// `replace_check`'s checks of the target, the flags and the admission; the permissions the mapping gets. A frame of its own (KT13).
#[inline(never)]
fn replace_admitted<M: PhysMem, X: Machine>(
    c: &mut CallCtx<'_, M, X>,
    a: &[u64; 6],
    (tpid, vid, file): (u64, kcore::aspace::VmoRef, bool),
    caller_job: kcore::job::JobId,
) -> Result<Perms, Status> {
    ready_target(c.procs, c.spaces, c.mem.ledger(), tpid)?;
    let (_, perms) = map_flags(c.mem.fam(vid).vmos, vid, file, a)?;
    let target_job = c.procs.job_of(tpid).ok_or(Status::BadState)?;
    map_admit(&mut *c.mem, caller_job, target_job, (vid, a[3], a[4]))?;
    Ok(perms)
}

/// The REPLACE's operation and its marks (NR5): the call is an operation of the space from here, its record made room for and charged first, so that nothing has
/// changed when there is none. A frame of its own (KT13).
#[inline(never)]
fn replace_op<M: PhysMem>(
    space: &mut AddressSpace,
    mem: &mut dyn MemAccess<M>,
    (start, len): (u64, u64),
    me: Tid,
) -> Result<(u32, u32), Refusal> {
    let token = space
        .op_begin(kcore::aspace::OpKind::Replace, me)
        .map_err(|x| (replace_status(x), None))?;
    match space.replace_begin_op_in(mem, start, len, token) {
        Ok(adopted) => Ok((token, adopted)),
        Err(x) => {
            let held_by = space.refused_by();
            space.op_cancel(token);
            Err((
                replace_status(x),
                (x == kcore::aspace::RegionError::Held).then_some(held_by),
            ))
        }
    }
}

/// `process_map` with REPLACE (T306), first part, in one section: every check of the mapping, then the regions in the range split at its edges and marked
/// replacing (`AddressSpace::replace_begin_in`), the records the call needs charged. A sibling sees the old mapping throughout. Every refusal of the
/// arguments is here; the end checks them again (a handle may be closed between).
#[allow(clippy::arithmetic_side_effects)] // INVARIANT: vaddr + length was checked against the user limit by `map_flags`
pub fn process_replace_begin<M: PhysMem, X: Machine>(
    c: &mut impl AsCall<M, X>,
    a: [u64; 6],
) -> Result<ReplaceCall, Status> {
    let c = &mut c.call();
    // (a section of its own: what an earlier one of the call left open is let go, as the kernel's new session holds nothing; OSP4 part 2)
    c.end();
    let (tpid, _, _, _, _) = replace_check(c, &a)?;
    let me = c.machine.current_tid();
    let CallCtx {
        mem,
        spaces,
        machine,
        ..
    } = c;
    let space = spaces.get_mut(tpid);
    let (token, adopted) = match replace_op(space, mem, (a[2], a[4]), me) {
        Ok(t) => t,
        Err((status, held_by)) => {
            if let Some(t) = held_by {
                machine.held_off(tpid, t);
            }
            return Err(status);
        }
    };
    Ok(ReplaceCall {
        tpid,
        start: a[2],
        end: a[2] + a[4],
        token,
        adopted,
        cursor: a[2],
        passes: 0,
    })
}

/// One step of a replacement's clearing: a batch of the range's translations dropped, and every hart's cached ones with them before the locks go
/// (TLB2: the frames stay with the old regions' VMOs until the end, which gives them back). `Ok(true)` when the pass reached the end of the range. **The pass is
/// made once** (NR6): the range is reserved and its regions held, so a map, a clone or a fault that meets it waits for the REPLACE's end, and nothing is mapped
/// there while the pass runs. A target that ended is BAD_STATE (its teardown takes its regions).
pub fn process_replace_step<M: PhysMem, X: Machine>(
    c: &mut impl AsCall<M, X>,
    call: &mut ReplaceCall,
) -> Result<bool, Status> {
    let c = &mut c.call();
    // (a section of its own: what an earlier one of the call left open is let go, as the kernel's new session holds nothing; OSP4 part 2)
    c.end();
    let CallCtx {
        procs,
        mem,
        machine,
        spaces,
        ..
    } = c;
    target_live(*procs, spaces, &mut **mem, call.tpid)?;
    let (cell, space) = spaces.parts(call.tpid);
    // (a pass begins where the range begins: one that started again would count a second, and `debug_stat` 430 and the tests would see it)
    if call.cursor == call.start {
        call.passes = call.passes.saturating_add(1);
    }
    let cleared = space.replace_clear_step(
        mem.mm(),
        &mut call.cursor,
        call.end,
        UNMAP_STEP_PTES,
        UNMAP_STEP_PTES.saturating_mul(kcore::aspace::SCAN_PER_PTE),
    );
    if cleared > 0 {
        // (before the locks go: a frame of an old region is given back at the end, and no hart may still reach it then)
        machine.shootdown_of_call((cell, space), nr::PROCESS_MAP);
    }
    Ok(call.cursor >= call.end)
}

/// The end of a replacement, in one section: the checks of the mapping again and every check of the swap (`AddressSpace::replace_prepare_in`), then
/// the new region's page tables built and charged (those of the old regions serve it, so a replacement of what was mapped builds few or none; J6, OD201:
/// the last thing that can fail), then the swap, which fails only for want of memory for the VMO's list of mappings in the window after the prepare, with another mapping of the VMO having used its room (`AddressSpace::replace_swap_in`: the range is then unmapped, and the abort that follows finds nothing marked). No page of the range was mapped since the clearing pass (NR6: the
/// range is reserved, and a fault on it waits for this call's end). `Err`: refused, nothing of the end changed (no table was built); the caller then
/// calls `process_replace_abort`.
pub fn process_replace_end<M: PhysMem, X: Machine>(
    c: &mut impl AsCall<M, X>,
    a: &[u64; 6],
    call: &ReplaceCall,
) -> Result<(), Status> {
    let c = &mut c.call();
    // (a section of its own: what an earlier one of the call left open is let go, as the kernel's new session holds nothing; OSP4 part 2)
    c.end();
    let (tpid, vid, perms, max_perms, koid) = replace_check(c, a)?;
    if tpid != call.tpid {
        return Err(Status::BadState);
    }
    replace_swap(c, call, (vid, koid, a[3] / 4096), (perms, max_perms))
}

/// `process_replace_end` after its checks: the swap's checks, the tables, then the swap. A frame of its own (KT13).
#[allow(clippy::arithmetic_side_effects)] // INVARIANT: end > start, both checked by the begin
#[inline(never)]
fn replace_swap<M: PhysMem, X: Machine>(
    c: &mut CallCtx<'_, M, X>,
    call: &ReplaceCall,
    what: (kcore::aspace::VmoRef, MapObj, u64),
    perms: (Perms, Perms),
) -> Result<(), Status> {
    let Some(job) = c
        .procs
        .job_of(call.tpid)
        .filter(|_| c.spaces.holds(call.tpid))
    else {
        return Err(Status::BadState);
    };
    replace_swap_in((&mut *c.spaces, &mut *c.mem), job, call, what, perms)
}

/// `replace_swap_in`'s prepare: the swap's checks (`AddressSpace::replace_prepare_in`), then the policy's own check again (T384), in the section that swaps the new region
/// in: `replace_check` looked, and the old regions' families were opened since, which let this VMO's go; a write under the policy in that window marked it, and the new
/// region may not be executable by what that left. A refusal undoes the prepare. A frame of its own (KT13).
#[allow(clippy::arithmetic_side_effects)] // INVARIANT: end > start, both checked by the begin
#[inline(never)]
fn replace_prepare<M: PhysMem>(
    space: &mut AddressSpace,
    mem: &mut dyn MemAccess<M>,
    (job, call): (JobId, &ReplaceCall),
    (vid, vmo_page, perms): (kcore::aspace::VmoRef, u64, Perms),
) -> Result<u64, Status> {
    let fam = space
        .replace_prepare_in(
            &mut *mem,
            (call.start, call.end - call.start, call.token),
            (vid, vmo_page),
            perms,
        )
        .map_err(replace_status)?;
    if !replace_policy(&mut *mem, job, (vid, perms)) {
        space.replace_unprepare_in(&mut *mem, vid, fam);
        return Err(Status::AccessDenied);
    }
    Ok(fam)
}

/// `replace_swap_in`'s policy check (T384): may the new region of VMO `vid` with `perms` be swapped in under the code-creation policy of `job`? Not an executable one of a
/// VMO written under it; a writable one marks the VMO (`Vmos::claim_code_write`), and is refused while the VMO is executable. A frame of its own (KT13).
#[inline(never)]
fn replace_policy<M: PhysMem>(
    mem: &mut dyn MemAccess<M>,
    job: JobId,
    (vid, perms): (kcore::aspace::VmoRef, Perms),
) -> bool {
    // (DSC4: the seal is looked at again in the section that swaps the region in, as the policy is: `replace_check` looked, and a seal may have come since)
    if perms.write && mem.fam(vid).vmos.is_write_barred(vid.id) {
        return false;
    }
    if mem.ledger().at(|j| j.may_make_exec(job)) {
        if perms.exec {
            mem.fam(vid).vmos.note_exec_view(vid.id);
        }
        return true;
    }
    let vmos = &mut *mem.fam(vid).vmos;
    !(perms.exec && !vmos.claim_code_exec(vid.id) || perms.write && !vmos.claim_code_write(vid.id))
}

/// `replace_swap` once the target's job is known (a frame of its own: KT13).
#[allow(clippy::arithmetic_side_effects)] // INVARIANT: end > start, both checked by the begin
#[inline(never)]
fn replace_swap_in<M: PhysMem>(
    (spaces, mem): (&mut crate::Spaces, &mut dyn MemAccess<M>),
    job: JobId,
    call: &ReplaceCall,
    (vid, koid, vmo_page): (kcore::aspace::VmoRef, MapObj, u64),
    (perms, max_perms): (Perms, Perms),
) -> Result<(), Status> {
    // (the clearing pass reached the end of the range, and nothing was mapped in it since: NR6)
    debug_assert!(
        call.cursor >= call.end,
        "a replacement's end before its clearing pass reached the end of the range"
    );
    let space = spaces.get_mut(call.tpid);
    let fam = replace_prepare(space, &mut *mem, (job, call), (vid, vmo_page, perms))?;
    // (T297, OD201: the tables the new region is touched through, built and charged after every check and before anything of the swap, all or
    // nothing; a large mapping's were built in slices before the call began, and only a table a sibling's unmap freed since is missing)
    if let Err(x) = replace_tables(space, &mut *mem, job, call, (vid, vmo_page)) {
        space.replace_unprepare_in(&mut *mem, vid, fam);
        return Err(region_status(x));
    }
    // (the swap merges with a neighbour that agrees, at the edges; it fails only for want of memory for the VMO's list of mappings, with the range unmapped)
    space
        .replace_swap_in(
            &mut *mem,
            (call.start, call.end, call.token),
            (vid, koid.koid, vmo_page, fam),
            (perms, max_perms),
            koid.viewed,
        )
        .map_err(replace_status)
}

/// The tables of the replacing mapping, charged exactly. A frame of its own (KT13).
#[allow(clippy::arithmetic_side_effects)] // INVARIANT: end > start, both checked by the begin
#[inline(never)]
fn replace_tables<M: PhysMem>(
    space: &mut kcore::aspace::AddressSpace,
    mem: &mut dyn MemAccess<M>,
    job: JobId,
    call: &ReplaceCall,
    (vid, vmo_page): (kcore::aspace::VmoRef, u64),
) -> Result<(), kcore::aspace::RegionError> {
    let pages = (call.end - call.start) / 4096;
    let geo = mem
        .fam(vid)
        .vmos
        .large_geo(vid.id, call.start, pages, vmo_page);
    let (jobs, mm) = mem.jobs_mm();
    space.reserve_tables_geo(mm, jobs, job, call.start, pages, geo)
}

/// Where block leaves go in a mapping of VMO `vid` (T318); a frame of its own (KT13).
#[inline(never)]
fn fam_large_geo<M: PhysMem>(
    mem: &mut dyn MemAccess<M>,
    vid: kcore::aspace::VmoRef,
    start: u64,
    pages: u64,
    vmo_page: u64,
) -> Option<kcore::aspace::LargeGeo> {
    mem.fam(vid).vmos.large_geo(vid.id, start, pages, vmo_page)
}

/// A replacement refused or given up: the old regions as they were (`AddressSpace::replace_abort_in`). A target that is gone has nothing to put back.
pub fn process_replace_abort<M: PhysMem, X: Machine>(
    c: &mut impl AsCall<M, X>,
    call: &ReplaceCall,
) {
    let c = &mut c.call();
    // (a section of its own: what an earlier one of the call left open is let go, as the kernel's new session holds nothing; OSP4 part 2)
    c.end();
    let CallCtx {
        procs, mem, spaces, ..
    } = c;
    if target_present(*procs, spaces, &mut **mem, call.tpid) {
        spaces
            .get_mut(call.tpid)
            .replace_abort_in(&mut **mem, (call.start, call.end), call.token);
    }
}

/// `process_map` with REPLACE without a switch point between its parts (the host tests): a large mapping's tables in slices first, then the begin, the
/// clearing steps and the end; a refusal anywhere puts everything back.
#[inline(never)]
fn replace_all<M: PhysMem, X: Machine>(c: &mut CallCtx<'_, M, X>, a: [u64; 6]) -> Reply {
    let mut a = a;
    let mut plan = tables_prepare(c, nr::PROCESS_MAP, &mut a).map_err(e)?;
    if let Some(p) = plan.as_mut() {
        build_all(c, p).map_err(e)?;
    }
    let r = replace_run(c, &a);
    if r.is_err() {
        if let Some(p) = plan.as_mut() {
            undo_all(c, p);
        }
    }
    r.map(|()| (None, None)).map_err(e)
}

/// `replace_all` after the tables: begin, steps, end, or the abort. A frame of its own (KT13).
#[inline(never)]
fn replace_run<M: PhysMem, X: Machine>(
    c: &mut CallCtx<'_, M, X>,
    a: &[u64; 6],
) -> Result<(), Status> {
    let mut call = process_replace_begin(c, *a)?;
    let r = loop {
        match process_replace_step(c, &mut call) {
            Ok(false) => continue,
            Ok(true) => break process_replace_end(c, a, &call),
            Err(s) => break Err(s),
        }
    };
    if r.is_err() {
        process_replace_abort(c, &call);
    }
    process_op_end(c, call.tpid, call.token);
    r
}

/// `process_unmap` without a switch point between the steps (the host tests).
#[inline(never)] // (KT13: its batch and cursors would otherwise sit in the frame of `proc_call`, and so on the stack of every call)
fn process_unmap_all<M: PhysMem, X: Machine>(c: &mut CallCtx<'_, M, X>, a: [u64; 6]) -> Reply {
    let call = process_unmap_begin(c, a).map_err(e)?;
    let r = loop {
        match process_unmap_step(c, call) {
            Ok(true) => break Ok(()),
            Ok(false) => {}
            Err(s) => break Err(s),
        }
    };
    process_op_end(c, call.tpid, call.token);
    if r.is_ok() {
        process_unmap_end(c, call);
    }
    r.map(|()| (None, None)).map_err(e)
}

/// A protect in chunks that `process_protect_begin` started: the regions of `[cursor, end)` have their new permissions, the page-table entries follow.
#[derive(Debug, Clone, Copy)]
pub struct ProtectCall {
    pub tpid: u64,
    pub cursor: u64,
    pub end: u64,
    start: u64,
    done: bool,
    downgraded: bool,
    exec_pages: u64,
}

/// Does the creation policy of process `tpid`'s job forbid it to make executable memory (DL3, OD423)? A frame of its own (KT13).
#[inline(never)]
fn target_forbids_code<M: PhysMem, X: Machine>(
    c: &mut CallCtx<'_, M, X>,
    tpid: u64,
) -> Result<bool, Status> {
    let tjob = c.procs.job_of(tpid).ok_or(Status::BadState)?;
    Ok(!c.mem.ledger().at(|j| j.may_make_exec(tjob)))
}

/// The protect's begin over the space and the refusal it makes (NR5): the status and, for a range a call holds, that call's operation. A frame of its own (KT13).
#[inline(never)]
fn protect_op<M: PhysMem>(
    space: &mut AddressSpace,
    mem: &mut dyn MemAccess<M>,
    (vaddr, length): (u64, u64),
    (perms, no_make_exec): (Perms, bool),
) -> Result<(), Refusal> {
    space
        .protect_begin_policed(mem, vaddr, length, perms, no_make_exec)
        .map_err(|x| match x {
            kcore::aspace::ProtectError::Denied => (Status::AccessDenied, None),
            kcore::aspace::ProtectError::TooMany => (Status::NoMemory, None),
            kcore::aspace::ProtectError::Quota => (Status::Quota, None),
            kcore::aspace::ProtectError::Held => (crate::refuse(), Some(space.refused_by())),
            _ => (Status::InvalidArgs, None),
        })
}

/// `process_protect`'s checks before the space is touched: the target, the flags and the range, the target ready, and whether its job may make code (DL3, OD423: a
/// read of the lock-free policy; a protect that raises a mapping to execute asks it). A frame of its own (KT13).
#[inline(never)]
fn protect_check<M: PhysMem, X: Machine>(
    c: &mut CallCtx<'_, M, X>,
    a: &[u64; 6],
) -> Result<(u64, bool), Status> {
    let (vaddr, length, flags) = (a[1], a[2], a[3]);
    let tpid = map_target(&c.objs, c.handles, a[0])?;
    if flags & !(PF_R | PF_W | PF_X) != 0
        || flags & PF_W != 0 && flags & PF_X != 0
        || !in_user_range(vaddr, length)
    {
        return Err(Status::InvalidArgs);
    }
    ready_target(c.procs, c.spaces, c.mem.ledger(), tpid)?;
    Ok((tpid, target_forbids_code(c, tpid)?))
}

/// `process_protect`, first part: every check, the split, and the new permissions of the regions. Every failure is here.
pub fn process_protect_begin<M: PhysMem, X: Machine>(
    c: &mut impl AsCall<M, X>,
    a: [u64; 6],
) -> Result<ProtectCall, Status> {
    let c = &mut c.call();
    // (a section of its own: what an earlier one of the call left open is let go, as the kernel's new session holds nothing; OSP4 part 2)
    c.end();
    let (vaddr, length, flags) = (a[1], a[2], a[3]);
    let (tpid, no_make_exec) = protect_check(c, &a)?;
    let CallCtx {
        mem,
        spaces,
        machine,
        ..
    } = c;
    let perms = flag_perms(flags);
    if let Err((status, held_by)) = protect_op(
        spaces.get_mut(tpid),
        mem,
        (vaddr, length),
        (perms, no_make_exec),
    ) {
        // (a replacement holds the range: the need is posted, and the kernel makes the call again after its end; NR5)
        if let Some(t) = held_by {
            machine.held_off(tpid, t);
        }
        return Err(status);
    }
    Ok(ProtectCall {
        tpid,
        cursor: vaddr,
        end: vaddr.saturating_add(length),
        start: vaddr,
        done: false,
        downgraded: false,
        exec_pages: 0,
    })
}

/// One step: bring a batch of page-table entries to the permissions of their regions. `Ok(true)` when the range is done.
pub fn process_protect_step<M: PhysMem, X: Machine>(
    c: &mut impl AsCall<M, X>,
    n: usize,
    call: &mut ProtectCall,
) -> Result<bool, Status> {
    let c = &mut c.call();
    // (a section of its own: what an earlier one of the call left open is let go, as the kernel's new session holds nothing; OSP4 part 2)
    c.end();
    let CallCtx {
        procs,
        machine,
        mem,
        spaces,
        ..
    } = c;
    target_live(*procs, spaces, &mut **mem, call.tpid)?;
    let (cell, space) = spaces.parts(call.tpid);
    let (done, st) = space.protect_step_in(
        mem,
        &mut call.cursor,
        call.end,
        UNMAP_STEP_PTES,
        UNMAP_STEP_PTES.saturating_mul(kcore::aspace::SCAN_PER_PTE),
    );
    call.downgraded |= st.downgraded;
    call.exec_pages = call.exec_pages.saturating_add(st.exec_pages);
    if st.downgraded {
        // a permission taken away may be cached by every hart, and the step let each family's lock go as it moved on (T305 B), so the shootdown is
        // here, before the call returns: a SNAPSHOT's write-protect (COW1) and any other reader of the table must not see a writable translation
        // the table no longer holds
        machine.shootdown_of_call((cell, space), n);
    }
    call.done = done;
    Ok(done)
}

/// The end: a permission taken away may still be cached by every hart; code made visible must reach every instruction fetch (M9: both before
/// the call returns).
pub fn process_protect_end<M: PhysMem, X: Machine>(
    c: &mut impl AsCall<M, X>,
    n: usize,
    call: ProtectCall,
) {
    let _ = n;
    let c = &mut c.call();
    // (DSC4: every entry is downgraded and every hart told: the regions that went read-only stop counting as writable, for `vmo_seal`. A call that stopped early leaves them counted)
    if call.done {
        let CallCtx {
            procs, mem, spaces, ..
        } = c;
        if target_live(*procs, spaces, &mut **mem, call.tpid).is_ok() {
            spaces
                .get_mut(call.tpid)
                .protect_settle(mem, call.start, call.end);
        }
    }
    let machine = &mut c.machine;
    if call.exec_pages > 0 {
        machine.icache_sync(call.exec_pages);
    }
}

#[inline(never)] // (KT13: its batch and cursors would otherwise sit in the frame of `proc_call`, and so on the stack of every call)
fn process_protect_all<M: PhysMem, X: Machine>(
    c: &mut CallCtx<'_, M, X>,
    n: usize,
    a: [u64; 6],
) -> Reply {
    let mut call = process_protect_begin(c, a).map_err(e)?;
    loop {
        match process_protect_step(c, n, &mut call) {
            Ok(true) => break,
            Ok(false) => {}
            Err(s) => {
                process_protect_end(c, n, call);
                return Err(e(s));
            }
        }
    }
    process_protect_end(c, n, call);
    Ok((None, None))
}

fn e(s: Status) -> (Status, Option<u64>, Option<u64>) {
    (s, None, None)
}

/// The permissions of the flags R, W, X (already checked: no other bit, never W with X). Read is implied by any of them; none of them is **no access**
/// (T306, NT's `PAGE_NOACCESS`): a guard page, whose region stays (with what it may be raised to) and whose pages have no translation.
fn flag_perms(flags: u64) -> Perms {
    Perms {
        read: flags & (PF_R | PF_W | PF_X) != 0,
        write: flags & PF_W != 0,
        exec: flags & PF_X != 0,
        user: true,
    }
}

/// Resolve a process handle and a VMO handle of the caller, checking them in the order SYSCALLS.md lists (BAD_HANDLE, WRONG_TYPE,
/// ACCESS_DENIED). Returns the target pid and the VMO id.
/// Is `[vaddr, vaddr + length)` a non-empty range inside the user half? (The range calls act only on regions, and regions are in the user half;
/// this keeps it so if a kernel-half region ever exists.)
fn in_user_range(vaddr: u64, length: u64) -> bool {
    length > 0
        && vaddr >= abi::user::BASE
        && vaddr
            .checked_add(length)
            .is_some_and(|end| end <= abi::user::TOP)
}

/// Does `[vaddr, vaddr + length)` touch the stack arena? Its regions are the kernel's (OD157 (1), T83 (6)): the stacks `thread_spawn` provisions
/// and frees, and a static-PIE's main stack. `process_map` at a fixed address and `process_unmap` refuse a range that touches it (INVALID_ARGS), so
/// no program maps where the kernel will place a stack, or takes one away.
pub fn in_stack_arena(vaddr: u64, length: u64) -> bool {
    let end = vaddr.saturating_add(length.max(1));
    vaddr < abi::user::STACK_ARENA_END && end > abi::user::STACK_ARENA_BASE
}

/// Does the region of `target` that starts at `vaddr` (if one does) touch the stack arena? (`process_unmap` of a whole region; a frame of its own:
/// KT13.)
#[inline(never)]
fn whole_region_in_stack_arena(space: &AddressSpace, vaddr: u64) -> bool {
    space
        .region_at_or_after(vaddr)
        .filter(|r| r.start == vaddr)
        .is_some_and(|r| in_stack_arena(r.start, r.pages.saturating_mul(4096)))
}

/// The mapping arena without the zones ANYWHERE keeps out of (the stack below `STACK_TOP` with its gaps, the main stack `own` with its gaps, the top's gap): up
/// to three stretches in address order, the unused ones empty. A frame of its own (KT13).
#[allow(clippy::arithmetic_side_effects)] // INVARIANT: the arena bounds are constants below the canonical limit; the gaps saturate
#[inline(never)]
fn arena_stretches(own: Option<(u64, u64)>) -> [(u64, u64); 3] {
    const GAP: u64 = abi::user::ANYWHERE_STACK_GAP_PAGES * 4096;
    let hi = abi::user::STACK_ARENA_BASE - GAP;
    let mut zones = [
        (
            abi::user::STACK_TOP - abi::user::STACK_RESERVE_PAGES * 4096 - GAP,
            abi::user::STACK_TOP + GAP,
        ),
        (hi, hi),
    ];
    if let Some((lo, end)) = own {
        zones[1] = (lo.saturating_sub(GAP), end.saturating_add(GAP));
        if zones[1].0 < zones[0].0 {
            zones.swap(0, 1);
        }
    }
    let mut out = [(0u64, 0u64); 3];
    let mut cut = abi::user::MAP_ARENA_BASE;
    for (slot, (z_lo, z_hi)) in out.iter_mut().zip(zones) {
        *slot = (cut, z_lo.min(hi).max(cut));
        cut = cut.max(z_hi);
    }
    if let Some(last) = out.get_mut(2) {
        *last = (cut.min(hi), hi);
    }
    out
}

/// No region and no range a live REPLACE reserves (NR6) in `[at, at + bytes)`. A frame of its own (KT13).
#[allow(clippy::arithmetic_side_effects)] // INVARIANT: the caller's `at + bytes` is inside the arena
#[inline(never)]
fn place_is_free(aspace: &kcore::aspace::AddressSpace, at: u64, bytes: u64) -> bool {
    !aspace.has_region_in(at, at + bytes) && !aspace.reserved_in(at, at + bytes)
}

/// Where an ANYWHERE mapping of `bytes` goes (MM7): the mapping arena `[MAP_ARENA_BASE, the stack arena)`, at a random page-aligned place that keeps
/// `ANYWHERE_STACK_GAP_PAGES` pages (T208, OD266 D2) from the main stack on both sides: the stack below `STACK_TOP` where a fixed-address program's is (the loader's
/// and `rt::spawn`'s), the base of the stack arena, and the main stack a started process has (`AddressSpace::main_stack`, where its spawner put it). Eight random positions are tried, then the first gap that
/// fits from a random start, wrapping once; `None` when nothing fits. Other mappings may be adjacent.
#[allow(clippy::arithmetic_side_effects)] // INVARIANT: the arena bounds are constants below the canonical limit; the chosen start is below `span`
pub fn place_anywhere(
    random_below: &mut dyn FnMut(u64) -> u64,
    aspace: &AddressSpace,
    bytes: u64,
    phase: Option<u64>,
) -> Option<u64> {
    const LO: u64 = abi::user::MAP_ARENA_BASE;
    const BLOCK: u64 = kcore::aspace::BLOCK_BYTES;
    const GAP: u64 = abi::user::ANYWHERE_STACK_GAP_PAGES * 4096;
    // (the stack and its gaps: nothing of ANYWHERE's lands in `[ZONE_LO, ZONE_HI)`, nor within a gap of the arena's top)
    const ZONE_LO: u64 = abi::user::STACK_TOP - abi::user::STACK_RESERVE_PAGES * 4096 - GAP;
    const ZONE_HI: u64 = abi::user::STACK_TOP + GAP;
    let hi = abi::user::STACK_ARENA_BASE - GAP;
    // (T318: for a LARGE VMO mapped from page `phase` of it, a place whose page number is congruent to `phase` modulo a block, so that the mapping's whole
    // blocks are 2 MiB leaves; the gap searched is a block longer, and the place is the first such address inside it)
    let slack = if phase.is_some() { BLOCK } else { 0 };
    if bytes.saturating_add(slack) > hi - LO {
        return None;
    }
    let fit = |at: u64| match phase {
        // (the first address at or above `at` with the page number's residue `p` modulo a block)
        Some(p) => {
            let want = (p % kcore::aspace::BLOCK_PAGES) * 4096;
            at + (want + BLOCK - at % BLOCK) % BLOCK
        }
        None => at,
    };
    let own = aspace.main_stack();
    let near_stack = |at: u64, len: u64| {
        own.is_some_and(|(lo, end)| {
            at < end.saturating_add(GAP) && at + len > lo.saturating_sub(GAP)
        })
    };
    let slots = (hi - LO - bytes - slack) / 4096 + 1;
    // eight random positions first; then the first gap that fits from a random start, wrapping once
    for _ in 0..8 {
        let at = fit(LO + random_below(slots) * 4096);
        if place_is_free(aspace, at, bytes)
            && !(at < ZONE_HI && at + bytes > ZONE_LO)
            && !near_stack(at, bytes)
        {
            return Some(at);
        }
    }
    // (the two sides of the stack's zone, in order: the gap is searched in each from the random start, then from the start of each)
    let sides = arena_stretches(own);
    let search = |from: u64| {
        sides
            .iter()
            .filter(|&&(lo, end)| end > lo)
            .find_map(|&(lo, end)| aspace.find_gap(lo, end, bytes + slack, from.max(lo)))
    };
    let from = LO + random_below(slots) * 4096;
    search(from).or_else(|| search(LO)).map(fit)
}

/// The VMO or File a `process_map` handle names, and whether it is a File (STR21: the one resolution that says which). A frame of its own (KT13).
#[inline(never)]
fn resolve_vmo_or_file(
    objs: &kcore::object::Registry<kcore::ipc::KObj>,
    caller: &klock::htcell::HtCell,
    vh: Handle,
) -> Result<(ipc::ObjRef, Option<(kcore::aspace::VmoRef, bool)>), Status> {
    ipc::resolve_with(objs, caller, vh, None, Rights::NONE, |o| match o {
        ipc::KObj::Vmo(id, _) => Some((*id, false)),
        ipc::KObj::File(id, _) => Some((*id, true)),
        _ => None,
    })
}

fn resolve_map_args(
    objs: &kcore::object::Registry<kcore::ipc::KObj>,
    caller: &klock::htcell::HtCell,
    ph: Handle,
    vh: Handle,
    flags: u64,
) -> Result<(u64, kcore::aspace::VmoRef, Perms, bool), Status> {
    // (both handles are looked at first, so that BAD_HANDLE for either comes before WRONG_TYPE for either)
    let (pe, tpid) = ipc::resolve_with(objs, caller, ph, None, Rights::NONE, |o| match o {
        ipc::KObj::Process(p) => Some(p.pid),
        _ => None,
    })?;
    // (STR20: a VMO or a File; a File's rights are numbered as a VMO's, so `VmoRights::MAP` and `EXECUTE` below are its MAP and EXECUTE)
    let (ve, vid) = resolve_vmo_or_file(objs, caller, vh)?;
    let tpid = tpid.ok_or(Status::WrongType)?;
    let (vid, file) = vid.ok_or(Status::WrongType)?;
    let mut need = VmoRights::MAP | Rights::READ;
    if flags & PF_W != 0 {
        need = need | Rights::WRITE;
    }
    if flags & PF_X != 0 {
        need = need | VmoRights::EXECUTE;
    }
    // (both kinds were checked just above, so each per-kind right is tested only against its own kind)
    if !pe.rights.has(ProcessRights::MAP_INTO) || !ve.rights.contains(need.rights()) {
        return Err(Status::AccessDenied);
    }
    // what the mapping may later be raised to: read always, write and execute as the VMO handle's rights allow
    let max = Perms {
        read: true,
        write: ve.rights.contains(Rights::WRITE),
        exec: ve.rights.has(VmoRights::EXECUTE),
        user: true,
    };
    Ok((tpid, vid, max, file))
}

/// `None`: `n` is not one of these calls. Each call is a frame of its own (KT13): this one only routes.
pub fn proc_call<M: PhysMem, X: Machine>(
    n: usize,
    a: [u64; 6],
    c: &mut PCtx<'_, M, X>,
) -> Option<Reply> {
    if is_mem_call(n) {
        return mem_call(n, a, c);
    }
    proc_call_in(n, &a, c)
}

/// Is `n` one of the memory calls (OMM3: they run over a [`CallCtx`], with no `OBJ0` in the kernel)?
pub fn is_mem_call(n: usize) -> bool {
    matches!(
        n,
        nr::PROCESS_MAP
            | nr::PROCESS_UNMAP
            | nr::PROCESS_PROTECT
            | nr::PROCESS_CLONE_REGION
            | nr::PROCESS_MAP_INFO
            | nr::PROCESS_SYNC_ICACHE
            | nr::VMO_CREATE_CHILD
            | nr::FILE_COPY
            | nr::VMO_SEAL
            | nr::VMO_DECOMMIT
            | nr::VMO_SET_SIZE
            | nr::RESOURCE_SWAP
    )
}

/// The memory calls ([`is_mem_call`]) over a call's context, each in one go (the host tests'; the kernel runs a large mapping's slices, an unmap's, a protect's and a
/// range call's batches as sections of their own with a switch point between them, and the small mapping, `vmo_create_child`, `process_sync_icache` and
/// `resource_swap` through this). `None`: `n` is not one of them.
pub fn mem_call<M: PhysMem, X: Machine>(
    n: usize,
    a: [u64; 6],
    c: &mut impl AsCall<M, X>,
) -> Option<Reply> {
    let c = &mut c.call();
    if n == nr::PROCESS_UNMAP {
        return Some(process_unmap_all(c, a));
    }
    if n == nr::PROCESS_PROTECT {
        return Some(process_protect_all(c, n, a));
    }
    if n == nr::VMO_SEAL {
        return Some(vmo_seal_all(c, a));
    }
    if n == nr::PROCESS_MAP && a[5] & abi::map_flags::REPLACE != 0 {
        // (T306: the old mappings' translations cleared in steps, then the swap in one section, as the kernel does it with switch points between)
        return Some(replace_all(c, a));
    }
    if n == nr::PROCESS_MAP || n == nr::PROCESS_CLONE_REGION {
        // (a mapping of more than `TABLE_CHUNK_PAGES` has its page tables built in slices first, as the kernel does it with a switch point between them)
        return Some(map_all(c, n, a));
    }
    if n == nr::VMO_DECOMMIT || n == nr::VMO_SET_SIZE {
        // (the steps the kernel runs with a switch point between them, run here one after another)
        return Some(vmo_range_all(c, n, a));
    }
    mem_call_in(n, &a, c, None)
}

/// `proc_call` for `PROCESS_MAP` and `PROCESS_CLONE_REGION` whose page tables `tables_step` has already built (the kernel runs the slices with a
/// switch point between them, then this): the mapping itself, in one section. `None`: `n` is not one of these.
pub fn proc_call_prebuilt<M: PhysMem, X: Machine>(
    n: usize,
    a: [u64; 6],
    gen: u32,
    c: &mut impl AsCall<M, X>,
) -> Option<Reply> {
    if n == nr::PROCESS_MAP || n == nr::PROCESS_CLONE_REGION {
        mem_call_in(n, &a, &mut c.call(), Some(gen))
    } else {
        None
    }
}

/// The memory calls that run in one section (a frame of its own: KT13).
#[inline(never)]
fn mem_call_in<M: PhysMem, X: Machine>(
    n: usize,
    a: &[u64; 6],
    c: &mut CallCtx<'_, M, X>,
    prebuilt: Option<u32>,
) -> Option<Reply> {
    // (a section of its own: what an earlier section of the call left open is let go, as the kernel's new session has nothing open; OSP4 part 2)
    c.end();
    let r = match n {
        nr::PROCESS_MAP => process_map(a, c, prebuilt),
        nr::VMO_CREATE_CHILD | nr::FILE_COPY => vmo_create_child(n, a, c),
        nr::PROCESS_CLONE_REGION => process_clone_region(a, c, prebuilt),
        nr::PROCESS_MAP_INFO => process_map_info(a, c),
        nr::PROCESS_SYNC_ICACHE => process_sync_icache(a, c),
        nr::RESOURCE_SWAP => resource_swap(a, c),
        _ => return None,
    };
    // (no call here runs the copy-on-write sync: the thread that logged a copy walks it over the mappings a space at a time at the tail of its call,
    // before it is back in user mode: COW1, MM8, T335 slice E)
    Some(r.map_err(e))
}

/// `proc_call`'s calls that are not memory calls, in one section (a frame of its own: KT13).
#[inline(never)]
fn proc_call_in<M: PhysMem, X: Machine>(
    n: usize,
    a: &[u64; 6],
    c: &mut PCtx<'_, M, X>,
) -> Option<Reply> {
    // (a section of its own: what an earlier section of the call left open is let go, as the kernel's new session has nothing open; OSP4 part 2)
    c.end();
    let r = match n {
        nr::PROCESS_CLONE_HANDLES => process_clone_handles(a, c),
        // `object_get_info(handle, topic, buffer, size)` (AC5): the record of the topic, a prefix of it copied to the caller
        nr::OBJECT_GET_INFO => crate::info::object_get_info(a, c),
        // `object_set_name(handle, ptr, len)` (OF6): replace the display name; **for display only (NM1)**
        nr::OBJECT_SET_NAME => crate::info::object_set_name(a, c),
        nr::MEMORY_PRESSURE_CREATE => memory_pressure_create(a, c),
        nr::PROCESS_SELF => process_self(c),
        _ => return None,
    };
    // (no call here runs the copy-on-write sync: the thread that logged a copy walks it over the mappings a space at a time at the tail of its call,
    // before it is back in user mode: COW1, MM8, T335 slice E)
    Some(r.map_err(e))
}

/// `proc_call`'s `nr::PROCESS_MAP` (a frame of its own: KT13).
#[allow(clippy::arithmetic_side_effects, clippy::expect_used)]
// INVARIANT: vaddr + length and offset + length were checked with checked_add against the user limit and the VMO's size; room in the handle table was checked before the insert of another view of the process
#[inline(never)]
fn process_map<M: PhysMem, X: Machine>(
    a: &[u64; 6],
    c: &mut CallCtx<'_, M, X>,
    prebuilt: Option<u32>,
) -> Result<(Option<u64>, Option<u64>), Status> {
    let (tpid, vid, max_perms, caller_job, koid) = map_handles(&c.objs, (c.handles, c.job), a)?;
    let (anywhere, perms, vaddr) = map_where(c, (tpid, vid, koid.file), a)?;
    map_commit_target(
        c,
        (tpid, caller_job),
        (vid, koid, vaddr),
        (a, perms, max_perms),
        prebuilt,
    )?;
    Ok((anywhere.then_some(vaddr), None))
}

/// `process_map`'s checks of the target and the flags, and where the mapping goes: whether the kernel chose the address, the permissions and the address. A
/// frame of its own (KT13).
#[inline(never)]
fn map_where<M: PhysMem, X: Machine>(
    c: &mut CallCtx<'_, M, X>,
    (tpid, vid, file): (u64, kcore::aspace::VmoRef, bool),
    a: &[u64; 6],
) -> Result<(bool, Perms, u64), Status> {
    ready_target(c.procs, c.spaces, c.mem.ledger(), tpid)?;
    let (anywhere, perms) = map_flags(c.mem.fam(vid).vmos, vid, file, a)?;
    let vaddr = map_vaddr(c, tpid, (anywhere, vid), a)?;
    Ok((anywhere, perms, vaddr))
}

/// What a mapping of VMO `vid` with permissions `perms` into process `tpid` may later be raised to (`max`, from the handle's rights), after the kernel's own limits on
/// executable and writable memory (DL3, OD423), or a refusal. Receiving is never affected: a handle that carries EXECUTE maps executable as it always did.
/// * **A VMO sealed against writes is never writable** (`vmo_seal` with WRITE, DSC4): its handle may still carry WRITE, but a mapping of it with write is ACCESS_DENIED and its ceiling has none.
/// * **The code-creation policy** (`abi::deny::MAKE_EXEC` of the target's job; a read of the lock-free policy): a handle with both WRITE and EXECUTE would let one VMO be
///   written in one place and executed in another, which is making code, so the mapping's ceiling has one of the two, and which is chosen by this call's flags (X, or
///   else W: a protect cannot switch it); and the call is ACCESS_DENIED if the VMO already has a mapping of the other kind (a writable one for an X request, an
///   executable one for a W request): a constant-time look at the VMO's counts of writable and executable mappings;
/// * **and the VMO's own mark** (T384): an X request is ACCESS_DENIED for a VMO a job under the policy ever wrote (`Vmos::code_written`: a `vmo_write` by one, or a mapping
///   of it made or raised to writable in one), and a W request marks it (`Vmos::claim_code_write`), so the unmapping of the writable mapping before the executable one is
///   made does not matter. Constant time, but the walk of the chain for an X request (at most `WALK_BUDGET` links, `Vmos::claim_code_exec`).
///
/// A frame of its own (KT13).
#[inline(never)]
fn map_policy<M: PhysMem, X: Machine>(
    c: &mut CallCtx<'_, M, X>,
    (tpid, vid): (u64, kcore::aspace::VmoRef),
    (perms, max): (Perms, Perms),
) -> Result<Perms, Status> {
    // (DSC4: a VMO sealed against writes is read-only to every mapping, as a child made without WRITE is: looked at in the section that makes the mapping, and `Vmos::seal` in the family's
    // hold that counts none writable, so a seal and a writable mapping are never both)
    let sealed = c.mem.fam(vid).vmos.is_write_barred(vid.id);
    if sealed && perms.write {
        return Err(Status::AccessDenied);
    }
    let max = Perms {
        write: max.write && !sealed,
        ..max
    };
    let tjob = c.procs.job_of(tpid).ok_or(Status::BadState)?;
    // (the check is on the VMO, not on the handle: a W+X handle narrowed twice, one copy without EXECUTE and one without WRITE, is the same VMO)
    if c.mem.ledger().at(|j| j.may_make_exec(tjob)) {
        // (T384: not covered, but an executable mapping shows its ancestors' pages: they are marked as seen executing, for a job under the policy that shares them)
        if perms.exec {
            c.mem.fam(vid).vmos.note_exec_view(vid.id);
        }
        return Ok(max);
    }
    let f = c.mem.fam(vid);
    let vmos = &*f.vmos;
    let other = if perms.exec {
        vmos.is_write_mapped(vid.id)
    } else {
        perms.write && vmos.is_exec_mapped(vid.id)
    };
    if other {
        return Err(Status::AccessDenied);
    }
    // (T384: the VMO's own memory of what a job under the policy wrote: executable only if it never was, and writable marks it, in this same section as the mapping
    // that follows. The mark stays if a later step of the call fails: it only ever refuses more)
    if perms.exec && !f.vmos.claim_code_exec(vid.id)
        || perms.write && !f.vmos.claim_code_write(vid.id)
    {
        return Err(Status::AccessDenied);
    }
    Ok(if !(max.write && max.exec) {
        max
    } else if perms.exec {
        Perms {
            write: false,
            ..max
        }
    } else {
        Perms { exec: false, ..max }
    })
}

/// `map_commit` into process `tpid`'s held space (a frame of its own: KT13).
#[inline(never)]
fn map_commit_target<M: PhysMem, X: Machine>(
    c: &mut CallCtx<'_, M, X>,
    (tpid, caller_job): (u64, JobId),
    at: (kcore::aspace::VmoRef, MapObj, u64),
    how: (&[u64; 6], Perms, Perms),
    prebuilt: Option<u32>,
) -> Result<(), Status> {
    let max = map_policy(c, (tpid, at.0), (how.1, how.2))?;
    let how = (how.0, how.1, max);
    let tjob = c.procs.job_of(tpid).ok_or(Status::BadState)?;
    if plan_it_first(&mut *c.machine, prebuilt, how.0[4] / 4096) {
        return Err(Status::BadState);
    }
    // (the tables built before this section are the ones it needs only if no free of tables touched the range since: the spaces were let go between the
    // check (`tables_current`) and here, T372; nothing is changed, and the caller builds what went and asks again)
    if tables_gone(
        c.spaces.get(tpid),
        prebuilt,
        (at.2, at.2.saturating_add(how.0[4])),
    ) {
        // (nothing is refused: the mark tells the rounds to build what went and ask again)
        c.machine.tables_stale();
        return Err(Status::BadState);
    }
    // (a refusal left by an earlier call is not this one's: `map_admit` can be refused before the gate that clears it)
    c.spaces.get_mut(tpid).take_refused_by();
    let r = map_commit(
        (tjob, c.spaces.get_mut(tpid)),
        &mut *c.mem,
        caller_job,
        at,
        (how.0, how.1, how.2, prebuilt.is_some()),
    );
    if r.is_err() {
        post_held(&mut *c.machine, c.spaces.get_mut(tpid), tpid);
    }
    r
}

/// A call that would build more than `TABLE_CHUNK_PAGES` pages of tables in its own section (`prebuilt` none) where the machine builds them in slices of sections of their
/// own (`Machine::plans_in_call` false, the kernel's): the call is large after all (a VMO grown, a region changed since the plan decided it was small, or a look in the plan
/// that said nothing). Nothing is built here: the mark `tables_stale` tells the kernel to plan the call again, and the answer is nothing a caller sees (NR9).
#[inline(never)]
fn plan_it_first<X: Machine>(machine: &mut X, prebuilt: Option<u32>, pages: u64) -> bool {
    if prebuilt.is_none() && pages > TABLE_CHUNK_PAGES && !machine.plans_in_call() {
        machine.tables_stale();
        true
    } else {
        false
    }
}

/// A mapping or a clone refused for a range a REPLACE reserves (NR6, `RegionError::Held`): the need to wait for the REPLACE's end is posted, as an unmap's is (NR5).
/// Nothing is posted for another refusal (`AddressSpace::map_gate` clears the refusal at its head, so one left by an earlier map is never read; the clone clears it at its head too). A frame of its own (KT13).
#[inline(never)]
fn post_held<X: Machine>(machine: &mut X, space: &mut kcore::aspace::AddressSpace, tpid: u64) {
    let t = space.take_refused_by();
    if t != 0 {
        machine.held_off(tpid, t);
    }
}

/// `process_map`'s handles: the target process, the VMO and the most the mapping may be raised to, the caller's job, and the VMO object's koid
/// (`map_koid`): every object read before the call's memory section (OSP4 part 2: `OBJ` before `VMO` and the ledger's gate).
#[inline(never)]
fn map_handles(
    objs: &kcore::object::Registry<kcore::ipc::KObj>,
    (handles, job): (Option<&klock::htcell::HtCell>, JobId),
    a: &[u64; 6],
) -> Result<(u64, kcore::aspace::VmoRef, Perms, JobId, MapObj), Status> {
    let caller = handles.ok_or(Status::BadState)?;
    let (tpid, vid, max_perms, file) =
        resolve_map_args(objs, caller, Handle(a[0]), Handle(a[1]), a[5])?;
    Ok((tpid, vid, max_perms, job, map_koid(objs, caller, a, file)))
}

/// The koid of the VMO object the caller's handle `a[1]` names (`Region::koid`, T208): what `process_map_info` reports of the mapping `process_map` makes. The
/// handles were checked by `map_handles` in the same section. A frame of its own (KT13).
#[inline(never)]
fn map_koid(
    objs: &kcore::object::Registry<kcore::ipc::KObj>,
    handles: &klock::htcell::HtCell,
    a: &[u64; 6],
    file: bool,
) -> MapObj {
    let koid = ipc::resolve(objs, handles, Handle(a[1]), None, Rights::NONE)
        .ok()
        .and_then(|r| objs.koid(r.id))
        .unwrap_or(0);
    // (STR7, STR20: a mapping made through a File that `file_create` made is counted in the file's `outside`; a private copy's own mappings are not counted in its file)
    let held = ipc::vmo_or_file_of(objs, handles, Handle(a[1]), Rights::NONE);
    let viewed = held.as_ref().is_ok_and(|h| h.counted());
    MapObj { koid, viewed, file }
}

/// For an ANYWHERE mapping of a LARGE VMO `vid` from byte `offset`: the first page it maps, so that it is placed where its address and its offset
/// agree modulo a block (T318). A frame of its own (KT13).
#[allow(clippy::arithmetic_side_effects)] // INVARIANT: a division by a constant
#[inline(never)]
fn large_phase<M: PhysMem>(
    mem: &mut dyn MemAccess<M>,
    vid: kcore::aspace::VmoRef,
    offset: u64,
) -> Option<u64> {
    mem.fam(vid).vmos.is_large(vid.id).then_some(offset / 4096)
}

/// Where `process_map`'s mapping goes: the address asked for, or for ANYWHERE the place chosen (`map_place`, with the phase of a LARGE VMO). A frame
/// of its own (KT13).
#[inline(never)]
fn map_vaddr<M: PhysMem, X: Machine>(
    c: &mut CallCtx<'_, M, X>,
    tpid: u64,
    (anywhere, vid): (bool, kcore::aspace::VmoRef),
    a: &[u64; 6],
) -> Result<u64, Status> {
    if !anywhere {
        return Ok(a[2]);
    }
    let phase = large_phase(&mut *c.mem, vid, a[3]);
    if !c.procs.present(tpid) || !c.spaces.holds(tpid) {
        return Err(Status::BadState);
    }
    map_place(c.spaces.get(tpid), &mut *c.machine, a[4], phase)
}

/// Where an ANYWHERE mapping of `length` bytes goes in `target` (at random among the places that fit in the mapping arena: MM7). NO_MEMORY:
/// none fits.
#[inline(never)]
fn map_place<X: Machine>(
    space: &AddressSpace,
    machine: &mut X,
    length: u64,
    phase: Option<u64>,
) -> Result<u64, Status> {
    place_anywhere(&mut |n| machine.random_below(n), space, length, phase).ok_or(Status::NoMemory)
}

/// `process_map`'s checks of its flags and its range (after the handles and the target): whether the kernel places the mapping (ANYWHERE), and
/// its permissions. A frame of its own (KT13).
#[allow(clippy::arithmetic_side_effects)] // INVARIANT: the VMO's size in bytes is below the user limit
#[inline(never)]
fn map_flags(
    vmos: &Vmos,
    vid: kcore::aspace::VmoRef,
    file: bool,
    a: &[u64; 6],
) -> Result<(bool, Perms), Status> {
    let (vaddr, offset, length, flags) = (a[2], a[3], a[4], a[5]);
    let aligned = |x: u64| x.is_multiple_of(4096);
    // ANYWHERE (MM7): the flag asks the kernel to choose a free place (`vaddr` must be 0), at random among those that fit in the
    // mapping arena. Every other argument is checked first (with the arena's start standing in for the address), so a refused
    // call costs no entropy.
    // (HD5: the reserved bits are named and refused, before any other argument is looked at beyond the handles)
    if flags & (abi::map_flags::SHADOW_STACK | abi::map_flags::RESERVED_9) != 0 {
        return Err(Status::NotSupported);
    }
    let anywhere = flags & abi::map_flags::ANYWHERE != 0;
    let replace = flags & abi::map_flags::REPLACE != 0;
    let growsdown = flags & abi::map_flags::GROWSDOWN != 0;
    let may_wait = flags & abi::map_flags::MAY_WAIT != 0;
    let flags = flags
        & !(abi::map_flags::ANYWHERE
            | abi::map_flags::REPLACE
            | abi::map_flags::GROWSDOWN
            | abi::map_flags::MAY_WAIT);
    // (REPLACE names the range it replaces: never with ANYWHERE, T306)
    if anywhere && (vaddr != 0 || replace) {
        return Err(Status::InvalidArgs);
    }
    // (KLIM4: a grow-down mapping commits the pages of a RESERVE VMO as faults reach them: no other kind of VMO, and no replacement of a range by one)
    if growsdown && (replace || !vmos.is_reserve(vid.id)) {
        return Err(Status::InvalidArgs);
    }
    let probe = if anywhere { abi::user::BASE } else { vaddr };
    let in_user = probe >= abi::user::BASE
        && probe
            .checked_add(length)
            .is_some_and(|end| end <= abi::user::TOP);
    let vmo_pages = vmos.pages(vid.id).ok_or(Status::BadHandle)?;
    let inside_vmo = offset
        .checked_add(length)
        .is_some_and(|end| end <= vmo_pages * 4096);
    if !aligned(probe)
        || !aligned(offset)
        || !aligned(length)
        || length == 0
        || flags & !(PF_R | PF_W | PF_X) != 0
        || (flags & PF_W != 0 && flags & PF_X != 0)
        || !in_user
        || !inside_vmo
        // (the stack arena's regions are the kernel's: OD157 (1), T83 (6))
        || (!anywhere && in_stack_arena(vaddr, length))
    {
        return Err(Status::InvalidArgs);
    }
    // (STR21, OD445: a mapping of a File, or of memory a user pager supplies, may make a touch wait for another program, and is made only by a caller that asked for that. Decided here, once: neither
    // the type nor `pager` ever changes, a fault asks nothing, and swap is the system's own and no pager of a program. After the handles' rights, before the table and the charge)
    if !may_wait && (file || vmos.is_pager(vid.id)) {
        return Err(Status::NotSupported);
    }
    Ok((anywhere, flag_perms(flags)))
}

/// `process_map`'s mapping of `length` bytes of VMO `vid` from `offset` at `vaddr` in `target`, with the page-table charge, after its last checks
/// (V1: a stranger's VMO is committed and not being shrunk). A frame of its own (KT13).
#[allow(clippy::arithmetic_side_effects)]
// INVARIANT: vaddr + length and offset + length were checked against the user limit and the VMO's size
#[inline(never)]
fn map_commit<M: PhysMem>(
    (tjob, space): (JobId, &mut AddressSpace),
    mem: &mut dyn MemAccess<M>,
    caller_job: JobId,
    (vid, koid, vaddr): (kcore::aspace::VmoRef, MapObj, u64),
    (a, perms, max_perms, prebuilt): (&[u64; 6], Perms, Perms, bool),
) -> Result<(), Status> {
    let (offset, length) = (a[3], a[4]);
    // (V1: a stranger's VMO is committed over the range, and not being taken away)
    map_admit(mem, caller_job, tjob, (vid, offset, length))?;
    map_region_made(
        space,
        mem,
        (vid, koid, vaddr),
        (offset, length),
        (perms, max_perms),
    )?;
    // (KLIM4: marked before the tables and the merge, with the space's lock held: no fault sees the region without it; `map_flags` checked the VMO)
    if a[5] & abi::map_flags::GROWSDOWN != 0 {
        map_growsdown(space, mem, (vid, vaddr))?;
    }
    if !prebuilt {
        map_tables((tjob, &mut *space), mem, (vid, vaddr, offset, length))?;
    }
    // a mapping that touches one of the same VMO with the same permissions becomes part of it (fewer regions)
    space.merge_near_in(mem, vaddr, vaddr + length);
    Ok(())
}

/// `map_commit`'s region: its record charged, the region made (a refusal gives the charge back). A frame of its own (KT13).
#[allow(clippy::arithmetic_side_effects)] // INVARIANT: length was checked against the VMO's size
#[inline(never)]
fn map_region_made<M: PhysMem>(
    space: &mut AddressSpace,
    mem: &mut dyn MemAccess<M>,
    (vid, koid, vaddr): (kcore::aspace::VmoRef, MapObj, u64),
    (offset, length): (u64, u64),
    (perms, max_perms): (Perms, Perms),
) -> Result<(), Status> {
    let f = mem.fam(vid);
    if koid.viewed && f.vmos.file_outside(vid.id).unwrap_or(0) == 0 {
        // (STR7: the view was closed, and with no other holder the maker was told: a mapping is never added to a file that shows no holder; as if the close came first)
        return Err(Status::BadHandle);
    }
    // The region's record is charged as kernel bytes, the region made, and only then the page tables its pages are touched through are built and
    // charged, exactly (T297, OD192: a touch needs no frame for one). The order matters: nothing can fail after a table is built, so a table that was
    // never reachable is never freed, and no hart can have cached a walk through it (TLB2). A large mapping's tables were built in slices before this
    // call, and are undone (with a shootdown) in slices if it fails: `tables_step`.
    space.reserve_regions(f.jobs, 1).map_err(region_status)?;
    if let Err(x) = space.map_region_obj(
        f.vmos,
        vaddr,
        length / 4096,
        (vid, koid.koid, offset / 4096),
        (perms, max_perms),
    ) {
        space.settle_regions(f.jobs);
        return Err(match x {
            kcore::aspace::RegionError::TooMany => Status::NoMemory,
            kcore::aspace::RegionError::Quota => Status::Quota,
            // (NR6: the range is one a REPLACE reserves: the caller posts the need, and the kernel makes the call again after the REPLACE's end)
            kcore::aspace::RegionError::Held => crate::refuse(),
            _ => Status::InvalidArgs,
        });
    }
    if koid.viewed {
        // (STR7: marked in the section that made the region, before the tables and the merge: a merge needs both halves to agree)
        space.set_viewed(f.vmos, vaddr);
    }
    Ok(())
}

/// Mark the mapping `map_commit` just made as one that grows down (KLIM4); it was checked to be a RESERVE VMO's, and a refusal takes the mapping away
/// again. A frame of its own (KT13).
#[inline(never)]
fn map_growsdown<M: PhysMem>(
    space: &mut AddressSpace,
    mem: &mut dyn MemAccess<M>,
    (vid, vaddr): (kcore::aspace::VmoRef, u64),
) -> Result<(), Status> {
    let f = mem.fam(vid);
    if space.set_growsdown(f.vmos, vaddr) {
        return Ok(());
    }
    let _ = space.unmap_region(f.mm, f.vmos, f.jobs, vaddr);
    Err(Status::InvalidArgs)
}

/// The page tables of a mapping `map_commit` just made, charged exactly; a refusal takes the mapping away again. A frame of its own (KT13).
#[allow(clippy::arithmetic_side_effects)]
// INVARIANT: vaddr + length and offset + length were checked against the user limit and the VMO's size
#[inline(never)]
fn map_tables<M: PhysMem>(
    (job, space): (JobId, &mut AddressSpace),
    mem: &mut dyn MemAccess<M>,
    (vid, vaddr, offset, length): (kcore::aspace::VmoRef, u64, u64, u64),
) -> Result<(), Status> {
    let f = mem.fam(vid);
    let geo = f
        .vmos
        .large_geo(vid.id, vaddr, length / 4096, offset / 4096);
    if let Err(x) = space.reserve_tables_geo(f.mm, f.jobs, job, vaddr, length / 4096, geo) {
        // (the region was just made: no page of it is mapped, and unmapping it gives back its record)
        let _ = space.unmap_region(f.mm, f.vmos, f.jobs, vaddr);
        return Err(region_status(x));
    }
    Ok(())
}

/// `process_map`'s last checks of the VMO against the jobs (V1): a stranger's VMO is committed over the range, and not being shrunk or decommitted.
/// A frame of its own (KT13).
#[allow(clippy::arithmetic_side_effects)] // INVARIANT: offset + length was checked against the VMO's size
#[inline(never)]
fn map_admit<M: PhysMem>(
    mem: &mut dyn MemAccess<M>,
    caller_job: JobId,
    target_job: JobId,
    (vid, offset, length): (kcore::aspace::VmoRef, u64, u64),
) -> Result<(), Status> {
    // A VMO charged to a job that is neither the caller's nor the address space owner's must already be committed over the
    // range (slice V, INVARIANTS V1): its pages are paid for, so a touch can neither fail nor charge a stranger, and a
    // process cannot be killed by a VMO it was handed. A parent mapping its own VMO, or one charged to the child's job,
    // into a child stays lazy.
    let f = mem.fam(vid);
    let vmo_job = f.vmos.job_of(vid.id);
    // (OD234: a pager's VMO is admitted whatever is committed, and a read-only child counts as committed: neither charges the stranger's touch to anyone)
    if vmo_job != Some(caller_job)
        && vmo_job != Some(target_job)
        && !f
            .vmos
            .stranger_may_map(vid.id, offset / 4096, length / 4096)
    {
        return Err(Status::BadState);
    }
    // (a stranger's mapping of pages being taken away would outlive the promise above: wait for the call to end)
    if vmo_job != Some(target_job) && f.vmos.busy_for_call(vid.id) {
        return Err(crate::refuse());
    }
    Ok(())
}

/// The `flags` of `vmo_create_child`: exactly one of SNAPSHOT and PRIVATE, and only PRIVATE may carry WRITABLE (OD235 (2)); the mode, and whether the child
/// is writable whatever the source handle's rights.
#[inline(never)]
fn child_mode_of(flags: u64) -> Result<(kcore::aspace::ChildMode, bool), Status> {
    use kcore::aspace::ChildMode;
    match flags {
        abi::child_flags::SNAPSHOT => Ok((ChildMode::Snapshot, false)),
        abi::child_flags::PRIVATE => Ok((ChildMode::Private, false)),
        f if f == abi::child_flags::PRIVATE | abi::child_flags::WRITABLE => {
            Ok((ChildMode::Private, true))
        }
        _ => Err(Status::InvalidArgs),
    }
}

/// The `flags` of `file_copy` (STR20): none, or WRITABLE; the mode is PRIVATE and whether the copy is writable whatever the File handle's WRITE. INVALID_ARGS for any other bit.
#[inline(never)]
fn file_copy_mode(flags: u64) -> Result<(kcore::aspace::ChildMode, bool), Status> {
    if flags & !abi::file_copy_flags::WRITABLE != 0 {
        return Err(Status::InvalidArgs);
    }
    Ok((
        kcore::aspace::ChildMode::Private,
        flags & abi::file_copy_flags::WRITABLE != 0,
    ))
}

/// The prepare step of `vmo_create_child`: the child's record and its charge, the source untouched (a frame of its own: KT13).
#[inline(never)]
fn child_prepare<M: PhysMem, X: Machine>(
    c: &mut CallCtx<'_, M, X>,
    id: kcore::aspace::VmoRef,
    (first, pages, bytes): (u64, u64, u64),
    job: JobId,
    (mode, writable): (kcore::aspace::ChildMode, bool),
    uid: u64,
) -> Result<kcore::aspace::VmoRef, Status> {
    use kcore::aspace::VmoError;
    // (STR18, U2: the child's content size is the exact length asked for, and its time of change the time it is made)
    let now = c.mem.now_ns();
    let f = c.mem.fam(id);
    let child = f
        .vmos
        .child_prepare_as(f.jobs, id.id, first, pages, job, mode, writable, uid)
        .map_err(|x| match x {
            VmoError::Gone => Status::BadHandle,
            VmoError::JobMismatch => Status::AccessDenied,
            VmoError::NotCopyable => Status::NotSupported,
            VmoError::NoMemory => Status::NoMemory,
            VmoError::Quota => Status::Quota,
            VmoError::Busy => crate::refuse(),
            _ => Status::InvalidArgs,
        })?;
    f.vmos.child_born(child.id, bytes, now);
    // (VID5: the frames a shallow SNAPSHOT copies its source's few own pages into, if it can have them; the attach decides again)
    if mode == kcore::aspace::ChildMode::Snapshot {
        f.vmos
            .child_stage(f.mm, f.jobs, (child.id, id.id), (first, pages));
    }
    Ok(child)
}

/// `proc_call`'s `nr::VMO_CREATE_CHILD` and `nr::FILE_COPY` (a frame of its own: KT13). The two are one call over two kinds (STR20): `vmo_create_child` makes a child of a **VMO** (never of one with a pager, or one above it) and
/// answers a VMO; `file_copy` makes a private copy of a **File** and answers a File.
#[allow(clippy::arithmetic_side_effects, clippy::expect_used)]
// INVARIANT: vaddr + length and offset + length were checked with checked_add against the user limit and the VMO's size; room in the handle table was checked before the insert of another view of the process
#[inline(never)]
fn vmo_create_child<M: PhysMem, X: Machine>(
    n: usize,
    a: &[u64; 6],
    c: &mut CallCtx<'_, M, X>,
) -> Result<(Option<u64>, Option<u64>), Status> {
    let (offset, bytes, job_handle, flags) = (a[1], a[2], a[3], a[4]);
    let file = n == nr::FILE_COPY;
    let (mode, force_writable) = if file {
        file_copy_mode(flags)?
    } else {
        child_mode_of(flags)?
    };
    // (STR18: the offset is whole pages; the length need not be: the child has `ceil(bytes / 4096)` pages and its content size is `bytes`)
    if !offset.is_multiple_of(4096) || bytes == 0 {
        return Err(Status::InvalidArgs);
    }
    let (id, payer, writable) = child_source(
        &c.objs,
        (c.handles, c.job),
        c.procs,
        &mut *c.mem,
        (a[0], job_handle),
        (mode, file),
    )?;
    // (OD235 (2): PRIVATE with WRITABLE is a private copy that can be written whatever the source handle's WRITE, charged its whole size now, as NT's
    // `FILE_MAP_COPY` commits a copy-on-write view of a section opened for read; its writes copy into it and never reach the source: COW1)
    // (STR20: a copy is writable only when WRITABLE asks, whatever the File handle's WRITE: the flag is the whole answer)
    let writable = if file {
        force_writable
    } else {
        writable || force_writable
    };
    // everything that can fail comes before the source changes: the handle's room, the quota, the bookkeeping (a child is of its source's family)
    let uid = child_uid_room(&mut *c.mem, id, mode)?;
    child_finish(
        c,
        (id, payer, uid),
        (offset, bytes),
        (mode, writable, (a[0], file)),
    )
    .map(|handle| (Some(handle), None))
}

/// The child's uid (and a SNAPSHOT's hidden node's after it), taken before any section (`MemAccess::uids`, CNT1), and the room for two VMOs in the source's
/// family. A frame of its own (KT13).
#[inline(never)]
fn child_uid_room<M: PhysMem>(
    mem: &mut dyn MemAccess<M>,
    id: kcore::aspace::VmoRef,
    mode: kcore::aspace::ChildMode,
) -> Result<u64, Status> {
    let uid = mem.uids(if mode == kcore::aspace::ChildMode::Snapshot {
        2
    } else {
        1
    })?;
    mem.fam(id).vmos.reserve_n(2)?;
    Ok(uid)
}

/// `vmo_create_child`'s last two steps: the child made (charged, not yet part of the family), then its object, handle and attach. A frame of its own (KT13).
#[inline(never)]
fn child_finish<M: PhysMem, X: Machine>(
    c: &mut CallCtx<'_, M, X>,
    (id, payer, uid): (kcore::aspace::VmoRef, kcore::job::Payer, u64),
    (offset, bytes): (u64, u64),
    (mode, writable, source): (kcore::aspace::ChildMode, bool, (u64, bool)),
) -> Result<u64, Status> {
    let job = payer.job();
    // (OD213 (9): a child made from a handle without WRITE is never writable, and is not charged its size, unless PRIVATE | WRITABLE asked for
    // a writable one: OD235 Q2 (a), T315)
    let pages = bytes.div_ceil(4096);
    let child = child_prepare(
        c,
        id,
        (offset / 4096, pages, bytes),
        job,
        (mode, writable),
        uid,
    )?;
    child_publish(
        c,
        payer,
        child,
        (id, offset / 4096, pages),
        (mode, writable, source),
    )
}

/// The rights of the handle `vmo_create_child` returns, from the source handle's `src`, whether the child is writable and whether the child's job may make executable
/// memory (OD213 (9): the child of a source handle without WRITE gets the VMO rights without WRITE and COMMIT, and rights only shrink, so no handle to it can ever
/// write or commit it; T326, OD241: and RESIZE only if the source handle had it, as a duplicate would, and never on a read-only child; **DL3, OD423: and EXECUTE only if
/// the source handle had it**, as a duplicate would, so a child never has an authority its source handle lacked; a **writable** child, which can hold code that
/// was never in the source, loses it too when its job's code-creation policy says it may not make executable memory, `abi::deny::MAKE_EXEC`; a read-only child can
/// hold only the source's bytes, which receiving does not change). A frame of its own (KT13).
#[inline(never)]
fn child_rights(src: Rights, (writable, file): (bool, bool), may_make_exec: bool) -> Rights {
    // (STR20: a private copy of a File is a File: its rights are a File's, never COMMIT or RESIZE)
    let mut rights = if file { Rights::FILE.0 } else { Rights::VMO.0 };
    if !writable {
        rights &= !(Rights::WRITE.0 | VmoRights::COMMIT.bits() | VmoRights::RESIZE.bits());
    }
    if !src.has(VmoRights::RESIZE) {
        rights &= !VmoRights::RESIZE.bits();
    }
    if !src.has(VmoRights::EXECUTE) || (writable && !may_make_exec) {
        rights &= !VmoRights::EXECUTE.bits();
    }
    Rights(rights)
}

/// The end of `vmo_create_child`: the child's object and the caller's handle to it (without them the child goes again), then the child attached
/// to its source (nothing can fail since `child_prepare`), and a SNAPSHOT's source write-protected (COW1). A frame of its own (KT13).
#[inline(never)]
fn child_publish<M: PhysMem, X: Machine>(
    c: &mut CallCtx<'_, M, X>,
    payer: kcore::job::Payer,
    child: kcore::aspace::VmoRef,
    (id, first, pages): (kcore::aspace::VmoRef, u64, u64),
    (mode, writable, (source, file)): (kcore::aspace::ChildMode, bool, (u64, bool)),
) -> Result<u64, Status> {
    let CallCtx {
        objs, handles, mem, ..
    } = c;
    let caller = handles.ok_or(Status::BadState)?;
    let may_make_exec = mem.ledger().at(|j| j.may_make_exec(payer.job()));
    let rights = child_rights(
        ipc::resolve_entry(caller, Handle(source), Rights::NONE).map_or(Rights::NONE, |e| e.rights),
        (writable, file),
        may_make_exec,
    );
    // (the object is made with the family's section ended (OSP4 part 2: `OBJ` before `VMO` and the ledger's gate), and its handle published only once the
    // child is attached: nothing reaches the child before)
    let obj = child_object(objs, caller.held_mut(), &mut **mem, payer, (child, file))?;
    // (STR7, STR20: a private copy made from a File that `file_create` made is a holder outside the file's maker, until its last reference goes)
    let viewed = source_is_counted(objs, caller, source, rights);
    child_attach_in(
        &mut **mem,
        objs,
        obj,
        (id, child, first, pages),
        (mode, viewed, file),
    )?;
    mem.end();
    let handle = ipc::object_publish(objs, caller.held_mut(), obj, rights);
    if mode == kcore::aspace::ChildMode::Snapshot {
        crate::walks::snapshot_walk(c, id, child);
    }
    Ok(handle.0)
}

/// Whether handle `source` names a File that `file_create` made (STR7, STR20), and if it does, whether the copy made from it (its handle's `rights`) can execute. A frame of its own (KT13).
#[inline(never)]
fn source_is_counted(
    objs: &Kobjs,
    handles: &klock::htcell::HtCell,
    source: u64,
    rights: Rights,
) -> Option<bool> {
    ipc::vmo_or_file_of(
        objs.registry_for_call(),
        handles,
        Handle(source),
        Rights::NONE,
    )
    .is_ok_and(|h| h.counted())
    .then_some(rights.has(VmoRights::EXECUTE))
}

/// `child_publish`'s attach of the prepared child, in a hold of the family (a frame of its own: KT13). The section was ended for the object: the
/// source may have gained frames since the prepare, and a SNAPSHOT's node pays for them here, before the attach; refused, the unpublished object goes,
/// and the prepared child with it, through the object's cleanup (QUOTA; a refusal only when a range call or a walk over the source, or over the hidden parent a reuse hangs under, began in it: the holder's need is posted, so the kernel waits for its end and makes the call again. A window that changed the prepare's choice of node is no refusal: `child_attach_paid` takes the shape that applies, NR4). A SNAPSHOT's fence goes up in the hold that attached the child: no write
/// anywhere copies a page of either until the walk has taken the write permission off every mapping of the source (T335 C).
#[inline(never)]
fn child_attach_in<M: PhysMem>(
    mem: &mut dyn MemAccess<M>,
    objs: &mut Kobjs,
    obj: kcore::object::ObjId,
    (id, child, first, pages): (kcore::aspace::VmoRef, kcore::aspace::VmoRef, u64, u64),
    (mode, viewed, file): (kcore::aspace::ChildMode, Option<bool>, bool),
) -> Result<(), Status> {
    let f = mem.fam(id);
    if mode == kcore::aspace::ChildMode::Snapshot {
        // (VID5: the frames staged at the prepare are kept only if the shallow plan still holds in this hold; and NR4: a source that gained a few pages of its own
        // since the prepare, which chose a reuse and staged nothing, gets its frames now, so that the shallow plan is the shape that applies, not a hidden node)
        f.vmos
            .child_settle(f.mm, f.jobs, (child.id, id.id), (first, pages));
        f.vmos
            .child_stage(f.mm, f.jobs, (child.id, id.id), (first, pages));
        // (settled again: what was staged just now is kept only if the shallow plan can have its slot in the hidden parent's set of children, else it goes back)
        f.vmos
            .child_settle(f.mm, f.jobs, (child.id, id.id), (first, pages));
    }
    if let Err(x) = f
        .vmos
        .child_attach_paid(f.jobs, child.id, id.id, first, pages, mode)
    {
        mem.end();
        objs.release(obj);
        return Err(match x {
            kcore::aspace::VmoError::Quota => Status::Quota,
            // (`settle_shape`'s slot for a reuse, or the heap's or the machine's refusal of the floor a new node needs: what a call that chose that shape from the start would answer)
            kcore::aspace::VmoError::NoMemory => Status::NoMemory,
            kcore::aspace::VmoError::Busy => crate::refuse(),
            // (the source went in the window the section was ended for: the child's object is made with no family held, and another thread of the caller's
            // process can close the source's last handle meanwhile; `child_attach_paid` checks it first, in either mode, and a VMO that is gone answers
            // BAD_HANDLE, SYSCALLS "Where the call takes effect")
            kcore::aspace::VmoError::Gone => Status::BadHandle,
            // (not reached: the other refusals of `child_attach_paid` are those above)
            kcore::aspace::VmoError::OutOfRange
            | kcore::aspace::VmoError::Device
            | kcore::aspace::VmoError::Fixed
            | kcore::aspace::VmoError::NotResizable
            | kcore::aspace::VmoError::JobMismatch
            | kcore::aspace::VmoError::HasChildren
            | kcore::aspace::VmoError::NeedPager
            | kcore::aspace::VmoError::NotSuppliable
            | kcore::aspace::VmoError::NotCopyable
            | kcore::aspace::VmoError::NotCommitted
            | kcore::aspace::VmoError::ReadOnly
            | kcore::aspace::VmoError::NotFile
            | kcore::aspace::VmoError::NeedGrant
            | kcore::aspace::VmoError::Granted
            | kcore::aspace::VmoError::Sealed
            | kcore::aspace::VmoError::Mapped
            | kcore::aspace::VmoError::ParentOpen
            | kcore::aspace::VmoError::Unclean => Status::BadState,
        });
    }
    if file {
        // (STR24: a private copy of a File, counted or not: a copy of a copy is no holder of the file's count, and its mappings are made through a File all the same)
        f.vmos.file_copy_mark(child.id);
    }
    if mode == kcore::aspace::ChildMode::Snapshot {
        f.vmos.snapshot_fence(id.id, child.id);
    } else if let Some(exec) = viewed {
        // (counted with the EXECUTE the child's handle was made with: it can run the file's bytes, and the file's maker reads `exec_out`)
        f.vmos.child_outside(child.id, id.id, exec);
    }
    Ok(())
}

/// `child_publish`'s object for the child, charged to `payer` and not yet published, made with the family's section ended; on a refusal the
/// child goes again. A frame of its own (KT13).
#[inline(never)]
fn child_object<M: PhysMem>(
    objs: &mut Kobjs,
    table: &mut kcore::handle::HandleTable,
    mem: &mut dyn MemAccess<M>,
    payer: kcore::job::Payer,
    (child, file): (kcore::aspace::VmoRef, bool),
) -> Result<kcore::object::ObjId, Status> {
    mem.end();
    let mut quota = ipc::Quota::new(mem.ledger(), payer);
    // (STR20: a private copy of a File is a File; a child of a VMO is a VMO)
    let made = if file {
        ipc::file_object_make(objs, table, (child, ipc::file_obj::COPY), &mut quota)
    } else {
        ipc::vmo_object_make(objs, table, child, &mut quota)
    };
    match made {
        Ok(o) => Ok(o),
        Err(x) => {
            // (a prepared child holds no reference on its source: the source may be gone, the child is what is released)
            let f = mem.fam(child);
            let _ = f.vmos.release(f.mm, f.jobs, child.id);
            Err(x)
        }
    }
}

/// What a refusal of `vmo_seal` is to a program: BAD_HANDLE (the VMO went), a refusal (a range call, a supply or a walk holds the VMO: the kernel waits for it, lending the caller's
/// priority, and calls again, the fence's need is posted: OD439), NOT_SUPPORTED (not an ordinary VMO), ACCESS_DENIED (`SEAL` is set already), BAD_STATE (`WRITE` while a writable mapping
/// lives, or of a child whose parent can be written).
fn seal_status(e: kcore::aspace::VmoError) -> Status {
    use kcore::aspace::VmoError;
    match e {
        VmoError::Gone => Status::BadHandle,
        VmoError::Busy => crate::refuse(),
        VmoError::NotCopyable => Status::NotSupported,
        VmoError::Sealed => Status::AccessDenied,
        _ => Status::BadState,
    }
}

/// `vmo_seal(vmo, seals)` (DSC4, OD428): the seals' bits (INVALID_ARGS past the four), the handle (WRITE), and, in one hold of the VMO's family, the seals (`Vmos::seal`). No walk and no
/// shootdown: the one seal that stops a mapping, `WRITE`, is refused while a writable one lives, and a mapping made later asks the VMO in the section that makes it. Nothing changes on an error.
/// A frame of its own (KT13).
#[inline(never)]
pub fn vmo_seal_in<M: PhysMem, X: Machine>(
    c: &mut CallCtx<'_, M, X>,
    a: [u64; 6],
) -> Result<(), Status> {
    if a[1] & !abi::vmo_seals::ALL != 0 {
        return Err(Status::InvalidArgs);
    }
    let caller = c.handles.ok_or(Status::BadState)?;
    let id = ipc::vmo_of(&c.objs, caller, Handle(a[0]), Rights::WRITE)?;
    let f = c.mem.fam(id);
    f.vmos.seal(id.id, a[1]).map_err(seal_status)
}

/// `vmo_seal` as the host tests run it (one section: there is no walk).
#[inline(never)]
fn vmo_seal_all<M: PhysMem, X: Machine>(c: &mut impl AsCall<M, X>, a: [u64; 6]) -> Reply {
    let c = &mut c.call();
    c.end();
    vmo_seal_in(c, a).map_err(e)?;
    Ok((None, None))
}

/// [`child_source`]'s source: `vmo_create_child` takes a VMO and `file_copy` a File, and the other kind is WRONG_TYPE (STR20). No handle of type VMO names memory with a pager above it: a VMO with a pager, or one
/// above it, is copied by a File, which the server makes first. A frame of its own (KT13).
#[inline(never)]
fn child_resolve<M: PhysMem>(
    objs: &kcore::object::Registry<kcore::ipc::KObj>,
    caller: &klock::htcell::HtCell,
    mem: &mut dyn MemAccess<M>,
    (vh, file): (u64, bool),
) -> Result<kcore::aspace::VmoRef, Status> {
    if file {
        return Ok(ipc::file_object_of(objs, caller, Handle(vh), Rights::READ)?.vmo);
    }
    let id = ipc::vmo_of(objs, caller, Handle(vh), Rights::READ)?;
    let reaches = mem.fam(id).vmos.pager_in_chain(id.id);
    mem.end();
    if reaches {
        return Err(Status::NotSupported);
    }
    Ok(id)
}

/// A SNAPSHOT's source is in the job the child is charged to, and no process of another job maps it (V1). A frame of its own (KT13).
#[inline(never)]
fn snapshot_source_check<M: PhysMem>(
    procs: &dyn crate::Procs,
    mem: &mut dyn MemAccess<M>,
    (id, job): (kcore::aspace::VmoRef, JobId),
) -> Result<(), Status> {
    let vmos = &mut *mem.fam(id).vmos;
    let vmo_job = vmos.job_of(id.id).ok_or(Status::BadHandle)?;
    if vmo_job != job {
        return Err(Status::AccessDenied);
    }
    stranger_verdict(procs, vmos, id, (0, u64::MAX), (vmo_job, false))
}

/// `vmo_create_child`'s source VMO (READ) and the job the child is charged to (MANAGE; the caller's own for handle 0), with the caller's job and
/// whether the source handle has WRITE (a child made from a handle without it is read-only, OD213 (9)). A
/// SNAPSHOT's pages never change payer (COW2), and are refused while a process of another job maps the source (V1: that mapping was made on the
/// promise that a write never fails on the VMO's job; a SNAPSHOT would make its next write a copy charged to that job). A frame of its own (KT13).
#[inline(never)]
fn child_source<M: PhysMem>(
    objs: &kcore::object::Registry<kcore::ipc::KObj>,
    (handles, own_job): (Option<&klock::htcell::HtCell>, JobId),
    procs: &dyn crate::Procs,
    mem: &mut dyn MemAccess<M>,
    (vh, job_handle): (u64, u64),
    (mode, file): (kcore::aspace::ChildMode, bool),
) -> Result<(kcore::aspace::VmoRef, kcore::job::Payer, bool), Status> {
    let caller = handles.ok_or(Status::BadState)?;
    let id = child_resolve(objs, caller, mem, (vh, file))?;
    let writable = ipc::resolve_entry(caller, Handle(vh), Rights::WRITE).is_ok();
    let job = ipc::payer_of(objs, caller, own_job, job_handle)?;
    if mode == kcore::aspace::ChildMode::Snapshot {
        snapshot_source_check(procs, mem, (id, job))?;
    }
    // (AC4: the job's creation policy, at the charge: the child's memory and its object are charged to the job the call names, the object through the payer, T329)
    let payer = mem
        .ledger()
        .at(|j| j.admit(job, abi::deny::VMO))
        .map_err(crate::job_status)?;
    Ok((id, payer, writable))
}

/// `proc_call`'s `nr::PROCESS_CLONE_REGION` (a frame of its own: KT13).
#[allow(clippy::arithmetic_side_effects, clippy::expect_used)]
// INVARIANT: vaddr + length and offset + length were checked with checked_add against the user limit and the VMO's size; room in the handle table was checked before the insert of another view of the process
#[inline(never)]
fn process_clone_region<M: PhysMem, X: Machine>(
    a: &[u64; 6],
    c: &mut CallCtx<'_, M, X>,
    prebuilt: Option<u32>,
) -> Result<(Option<u64>, Option<u64>), Status> {
    let (vaddr, mode) = (a[2], a[3]);
    if (mode != abi::clone_mode::SHARE && mode != abi::clone_mode::SNAPSHOT)
        || !vaddr.is_multiple_of(4096)
    {
        return Err(Status::InvalidArgs);
    }
    let snapshot = mode == abi::clone_mode::SNAPSHOT;
    let cl = clone_check(c, a, snapshot)?;
    clone_do(c, &cl, prebuilt)?;
    Ok((None, None))
}

/// A `process_clone_handles` under way (OD235 (5), OD407 (5), KLIM5): what [`clone_handles_begin`] decided and [`clone_handles_step`] goes on from. The kernel
/// drives the steps, each in a section of its own (`CloneRun::step_tables` says which tables it holds), with a preemption point between two; it keeps nothing else between them.
#[derive(Debug)]
pub struct CloneRun {
    spid: u64,
    tpid: u64,
    job: JobId,
    /// Whether the room is made and paid for, and the copy is what is left.
    copying: bool,
}

impl CloneRun {
    /// The source's and the target's process ids.
    pub fn processes(&self) -> (u64, u64) {
        (self.spid, self.tpid)
    }
}

/// `proc_call`'s `nr::PROCESS_CLONE_HANDLES` on the host (the kernel takes the steps below itself, a section each): the whole call in one hold of both tables.
#[inline(never)]
fn process_clone_handles<M: PhysMem, X: Machine>(
    a: &[u64; 6],
    c: &mut PCtx<'_, M, X>,
) -> Result<(Option<u64>, Option<u64>), Status> {
    let Some(mut run) = clone_handles_begin(a, c)? else {
        return Ok((None, None));
    };
    while !clone_handles_step(&mut run, c)? {}
    Ok((None, None))
}

/// `process_clone_handles(source, target)` (OD235 (5), T315, a frame of its own: KT13) copies every handle of the source that has DUPLICATE into the same slot,
/// with the same generation and rights, of the target's table (which has never held a handle), so that a handle value means the same object in the target as in
/// the source (as NT's inherited handles do). CLONE_FROM on the source and START on the target (resolved in the caller's table), both running, both in the same
/// job (ACCESS_DENIED otherwise: the copies are charged to the target's job, and a stranger's authority is not moved into it) and the target's table never
/// having held a handle (BAD_STATE otherwise). It works in steps (KW1, AC7), a section holding the two tables each and a preemption point between two:
///
/// 1. **This one** (the first section): the checks, then the target's table is marked as being cloned into (no handle can be inserted, `process_start` is
///    refused, a second clone is refused) for `n` slots, `n` being the source's slot count now (a slot it makes later is not copied). Nothing is allocated.
/// 2. [`clone_handles_step`] makes the room for the `n` slots (their vector, the free list and the readers' cells), [`CLONE_RESERVE`](kcore::handle::CLONE_RESERVE)
///    slots a step, each step holding the target's table alone and charging what it made to the target's job as kernel bytes (QUOTA or NO_MEMORY, and then the
///    step's room is given back and the target is empty and unmarked, with the room the earlier steps paid for).
/// 3. Then it copies [`CLONE_SLICE`](kcore::handle::CLONE_SLICE) slots a step, each handle taking a new reference of its object. Nothing in the copy can fail.
///
/// The copy is not one snapshot of the source: each slice is the source as it was in its own section. No authority is made by that (every handle copied was held
/// with DUPLICATE at some instant of the call). Returns the run to step, or `None` when there is nothing to copy (the source has no slot).
#[inline(never)]
pub fn clone_handles_begin<M: PhysMem, X: Machine>(
    a: &[u64; 6],
    c: &mut PCtx<'_, M, X>,
) -> Result<Option<CloneRun>, Status> {
    let PCtx {
        objs, procs, me, ..
    } = c;
    let (spid, tpid, job) = clone_handles_check(a, objs, procs, *me)?;
    let source = procs.get(&spid).ok_or(Status::BadState)?;
    let target = procs.get(&tpid).ok_or(Status::BadState)?;
    let n = source.handles.held_ref().slot_count();
    let limit = source.handles.held_ref().handle_limit();
    // (one process is both: its table has no slot, and so has nothing to copy: the call is not made on one table twice)
    if spid == tpid {
        return Ok(None);
    }
    target.handles.held_mut().clone_begin(n, limit)?;
    Ok(target.handles.held_ref().is_cloning().then_some(CloneRun {
        spid,
        tpid,
        job,
        copying: false,
    }))
}

impl CloneRun {
    /// The tables a step holds: the target's while the room is made (only it is written), both while the handles are copied (the source's is read).
    pub fn step_tables(&self) -> crate::handles::TableNeed {
        if self.copying {
            crate::handles::TableNeed::Pair(self.spid, self.tpid)
        } else {
            crate::handles::TableNeed::One(self.tpid)
        }
    }
}

/// One step of a `process_clone_handles` (see [`clone_handles_begin`]), under the locks `CloneRun::step_tables` says: a step of the room (each step pays for what
/// it made), or a slice of the copy. `Ok(true)` when the call is done. BAD_STATE when the source or the target has ended meanwhile (while the room is made, a
/// target that lives is given back as it was, with the room made so far, and can be cloned into again; once the copy has begun it is left as it is, for its teardown,
/// and can never be started); QUOTA or NO_MEMORY from a step of the room (the step's room is given back, and the target is as above). The copy cannot fail.
#[inline(never)]
pub fn clone_handles_step<M: PhysMem, X: Machine>(
    run: &mut CloneRun,
    c: &mut PCtx<'_, M, X>,
) -> Result<bool, Status> {
    let PCtx {
        objs, procs, mem, ..
    } = c;
    let target = procs.get(&run.tpid).ok_or(Status::BadState)?;
    // (a source whose record is gone is an ended one: the target is given back below, as for one that is ending)
    let source = procs.get(&run.spid);
    // (a process that has ended is being torn down, which empties its table a slice at a time: no handle may be added to it, nor a dying table read as a source)
    if source.is_none_or(|s| s.exit_code().is_some() || s.killed().is_some())
        || target.exit_code().is_some()
        || target.killed().is_some()
    {
        if !run.copying && target.exit_code().is_none() && target.killed().is_none() {
            let _ = target.handles.held_mut().clone_cancel();
        }
        return Err(Status::BadState);
    }
    if !run.copying {
        let jobs = mem.ledger();
        let job = run.job;
        let ready = target.handles.held_mut().clone_reserve(|n| {
            jobs.at(|j| j.charge(job, kcore::job::Resource::KernelBytes, n))
                .map_err(crate::job_status)
        })?;
        run.copying = ready;
        return Ok(false);
    }
    // (not the target's own process object: its creator's handle is the kill-on-close one, and a copy in its own table would keep it alive)
    let own = target.obj();
    let source = source.ok_or(Status::BadState)?; // (cannot be none here: checked above)
    target
        .handles
        .held_mut()
        .clone_slice(source.handles.held_ref(), objs, own)
}

/// A `process_clone_handles` given up between two steps (its caller was killed), under the target's table only (`TableNeed::One`): while the room is made the target
/// is given back as it was; once the copy has begun it stays as it is. Never fails.
#[inline(never)]
pub fn clone_handles_cancel<M: PhysMem, X: Machine>(run: &CloneRun, c: &mut PCtx<'_, M, X>) {
    if run.copying {
        return;
    }
    if let Some(target) = c.procs.get(&run.tpid) {
        if target.exit_code().is_none() && target.killed().is_none() {
            let _ = target.handles.held_mut().clone_cancel();
        }
    }
}

/// The process id a handle of `me` names, with `need` (a frame of its own: KT13).
#[inline(never)]
fn right_pid(
    need: ProcessRights,
    objs: &kcore::object::Registry<kcore::ipc::KObj>,
    procs: &ProcTable,
    me: u64,
    h: u64,
) -> Result<u64, Status> {
    let caller = procs.get(&me).ok_or(Status::BadState)?;
    let (_, pid, _, _) = ipc::process_of(objs, &caller.handles, Handle(h), need)?;
    Ok(pid)
}

/// The checks of `process_clone_handles`, in the order of SYSCALLS.md: the two handles (source first), then their job, the processes' state and the
/// target's table. Returns the two process ids and the target's job.
#[inline(never)]
fn clone_handles_check(
    a: &[u64; 6],
    objs: &kcore::object::Registry<kcore::ipc::KObj>,
    procs: &ProcTable,
    me: u64,
) -> Result<(u64, u64, JobId), Status> {
    // (the source is read: CLONE_FROM; the target is set up for starting: START)
    let spid = right_pid(ProcessRights::CLONE_FROM, objs, procs, me, a[0])?;
    let tpid = right_pid(ProcessRights::START, objs, procs, me, a[1])?;
    let source = procs.get(&spid).ok_or(Status::BadState)?;
    let target = procs.get(&tpid).ok_or(Status::BadState)?;
    if source.job != target.job {
        return Err(Status::AccessDenied);
    }
    if source.exit_code().is_some()
        || source.killed().is_some()
        || target.exit_code().is_some()
        || target.killed().is_some()
    {
        return Err(Status::BadState);
    }
    let job = target.job;
    // (never held a handle: a table that was used and emptied is refused as well, as `start_ready` refuses it; and one a clone is filling)
    if target.handles.held_ref().slot_count() != 0 || target.handles.held_ref().is_cloning() {
        return Err(Status::BadState);
    }
    Ok((spid, tpid, job))
}

/// A `process_clone_region` call, checked (`clone_check`).
struct CloneCall {
    tpid: u64,
    vaddr: u64,
    region: kcore::aspace::RegionInfo,
    vmo_job: JobId,
    target_job: JobId,
    snapshot: bool,
}

/// The pages at the start of `(from, pages)` of VMO `vmo` that nothing in its chain holds (`Vmos::uncommitted_prefix_step`), a slice at a time (VID4): a slice
/// that spends its budget ends the section (`MemAccess::end`: `fam` goes on with a section of the family that is still open, so asking again is not enough) and the next
/// opens by the VMO's `VmoRef`; a family that changed meanwhile makes the walk begin again, and after two such restarts it finishes in one hold. The gap is used in
/// later sections of the clone (`clone_grown` makes the lower part's VMO in one of its own, `clone_part` opens the source again): the source's address space is held, and
/// the clone checks what it maps against the VMO then.
pub fn uncommitted_gap<M: PhysMem>(
    mem: &mut dyn MemAccess<M>,
    vmo: kcore::aspace::VmoRef,
    (from, pages): (u64, u64),
) -> u64 {
    let mut rs = kcore::aspace::Resume::NEW;
    loop {
        let f = mem.fam(vmo);
        if let Some(gap) = f.vmos.uncommitted_prefix_step(vmo.id, from, pages, &mut rs) {
            return gap;
        }
        mem.end();
    }
}

/// `process_clone_region` after its checks: the page-table charge, the VMO to map (`clone_source`), the mapping (`clone_map`) and a SNAPSHOT
/// child's attach (`clone_attach`). A frame of its own (KT13).
#[allow(clippy::arithmetic_side_effects)] // INVARIANT: the page-table estimate is pages / 512 + 4
#[inline(never)]
fn clone_do<M: PhysMem, X: Machine>(
    c: &mut CallCtx<'_, M, X>,
    cl: &CloneCall,
    prebuilt: Option<u32>,
) -> Result<(), Status> {
    if plan_it_first(&mut *c.machine, prebuilt, cl.region.pages) {
        return Err(Status::BadState);
    }
    // (the tables built before this section are the ones it needs only if no free of tables touched the range since: T372, as `map_commit_target`)
    if tables_gone(
        c.spaces.get(cl.tpid),
        prebuilt,
        (cl.vaddr, cl.vaddr + cl.region.pages * 4096),
    ) {
        c.machine.tables_stale();
        return Err(Status::BadState);
    }
    let prebuilt = prebuilt.is_some();
    // (KLIM4: a grow-down stack is cloned from its first page that has anything behind it; the child's stack below that is a RESERVE VMO of its own, which
    // grows by the fault as the parent's did, and costs nothing to make: a fork does not pay for 8 MiB of stack, only for the pages the parent has)
    if cl.snapshot && cl.region.grows {
        // (the walk up the region's chain is sliced, VID4: each slice is a section, and a slice that ends the walk's budget ends its section and opens the next by the
        // VMO's `VmoRef`; a family that changed meanwhile makes it begin again, and after two such restarts it finishes in one hold)
        let gap = uncommitted_gap(
            &mut *c.mem,
            cl.region.vmo,
            (cl.region.vmo_page, cl.region.pages),
        );
        if gap > 0 {
            return clone_grown(c, cl, gap, prebuilt);
        }
    }
    clone_part(
        c,
        cl,
        &cl.region,
        (cl.vaddr, cl.vaddr + cl.region.pages * 4096),
        (prebuilt, cl.snapshot),
    )
}

/// One part of a clone: the VMO to map (`clone_source`: a SNAPSHOT's child and its hidden node take two uids first, before the section, `MemAccess::uids`,
/// CNT1), the mapping of `region` over `start .. end` (`clone_map`) and the child's attach. A frame of its own (KT13).
#[inline(never)]
fn clone_part<M: PhysMem, X: Machine>(
    c: &mut CallCtx<'_, M, X>,
    cl: &CloneCall,
    region: &kcore::aspace::RegionInfo,
    (start, end): (u64, u64),
    (prebuilt, snapshot): (bool, bool),
) -> Result<(), Status> {
    let uid = if snapshot { Some(c.mem.uids(2)?) } else { None };
    let (map_vmo, map_page, child) = {
        let f = c.mem.fam(region.vmo);
        clone_source((f.mm, f.vmos), f.jobs, region, cl.vmo_job, uid)?
    };
    clone_map(
        c,
        cl.tpid,
        region,
        (start, end, cl.target_job, prebuilt),
        (map_vmo, map_page, child),
    )?;
    if let Some(ch) = child {
        clone_attach(c, ch, region);
    }
    Ok(())
}

/// `clone_do` of a grow-down region whose first `gap` pages have nothing behind them (KLIM4): those pages are a new RESERVE VMO in the target's job, mapped
/// grow-down (nothing is charged), and the rest is the SNAPSHOT child as for any region. A frame of its own (KT13).
#[allow(clippy::arithmetic_side_effects)] // INVARIANT: gap is at most the region's pages; the region's end was checked
#[inline(never)]
fn clone_grown<M: PhysMem, X: Machine>(
    c: &mut CallCtx<'_, M, X>,
    cl: &CloneCall,
    gap: u64,
    prebuilt: bool,
) -> Result<(), Status> {
    let fresh = clone_low(c, cl, gap, prebuilt)?;
    let end_low = cl.vaddr + gap * 4096;
    if gap == cl.region.pages {
        return Ok(());
    }
    let high = kcore::aspace::RegionInfo {
        pages: cl.region.pages - gap,
        vmo_page: cl.region.vmo_page + gap,
        ..cl.region
    };
    let rest = clone_part(
        c,
        cl,
        &high,
        (end_low, cl.vaddr + cl.region.pages * 4096),
        (prebuilt, true),
    );
    if rest.is_err() {
        // (nothing of the call is left: the lower part goes again; no page of it was ever mapped)
        clone_unmap_low(c, cl, (fresh, gap));
    }
    rest
}

/// `clone_grown`'s lower part: a new RESERVE VMO for the first `gap` pages, mapped grow-down at the clone's address; the region holds the VMO's reference
/// when this returns. A frame of its own (KT13).
#[allow(clippy::arithmetic_side_effects)] // INVARIANT: gap is at most the region's pages; the region's end was checked
#[inline(never)]
fn clone_low<M: PhysMem, X: Machine>(
    c: &mut CallCtx<'_, M, X>,
    cl: &CloneCall,
    gap: u64,
    prebuilt: bool,
) -> Result<kcore::aspace::VmoRef, Status> {
    let fresh = clone_fresh_reserve(&mut *c.mem, gap, cl.target_job)?;
    let low = kcore::aspace::RegionInfo {
        pages: gap,
        vmo: fresh,
        koid: 0,
        vmo_page: 0,
        grows: true,
        // (a RESERVE VMO of the kernel's own: no file's maker counts it)
        viewed: false,
        ..cl.region
    };
    let end_low = cl.vaddr + gap * 4096;
    let placed = clone_map(
        c,
        cl.tpid,
        &low,
        (cl.vaddr, end_low, cl.target_job, prebuilt),
        (fresh, 0, None),
    );
    let marked = placed.and_then(|()| clone_mark_grows(c, cl.tpid, fresh, cl.vaddr));
    {
        // (the region holds its own reference now, or nothing was made)
        let f = c.mem.fam(fresh);
        let _ = f.vmos.release(f.mm, f.jobs, fresh.id);
    }
    marked?;
    Ok(fresh)
}

/// A new RESERVE VMO of `pages` pages in a family of its own, charged to `job` (nothing: RESERVE). A frame of its own (KT13).
#[inline(never)]
fn clone_fresh_reserve<M: PhysMem>(
    mem: &mut dyn MemAccess<M>,
    pages: u64,
    job: JobId,
) -> Result<kcore::aspace::VmoRef, Status> {
    let uid = mem.uids(1)?;
    let f = mem.fresh()?;
    f.vmos.reserve_one()?;
    f.vmos
        .create_with(f.jobs, pages, job, true, uid)
        .map_err(|x| match x {
            kcore::aspace::VmoError::Quota => Status::Quota,
            _ => Status::NoMemory,
        })
}

/// Mark the region just made at `vaddr` in `tpid` as one that grows down (its VMO `vmo` is RESERVE). A frame of its own (KT13).
#[inline(never)]
fn clone_mark_grows<M: PhysMem, X: Machine>(
    c: &mut CallCtx<'_, M, X>,
    tpid: u64,
    vmo: kcore::aspace::VmoRef,
    vaddr: u64,
) -> Result<(), Status> {
    let CallCtx { mem, spaces, .. } = c;
    let f = mem.fam(vmo);
    if spaces.get_mut(tpid).set_growsdown(f.vmos, vaddr) {
        Ok(())
    } else {
        let _ = spaces
            .get_mut(tpid)
            .unmap_region(f.mm, f.vmos, f.jobs, vaddr);
        Err(Status::InvalidArgs)
    }
}

/// `clone_grown`'s lower region taken away again after the rest failed, and the page tables it had built given back to the target's job (nothing of the
/// target ever ran, so no walk of them is cached: no flush is owed). A frame of its own (KT13).
#[inline(never)]
fn clone_unmap_low<M: PhysMem, X: Machine>(
    c: &mut CallCtx<'_, M, X>,
    cl: &CloneCall,
    (fresh, gap): (kcore::aspace::VmoRef, u64),
) {
    let CallCtx { mem, spaces, .. } = c;
    let f = mem.fam(fresh);
    let target = spaces.get_mut(cl.tpid);
    let _ = target.unmap_region(f.mm, f.vmos, f.jobs, cl.vaddr);
    target.release_tables(f.mm, f.jobs, cl.target_job, cl.vaddr, gap);
}

/// A SNAPSHOT clone's child joins the family only now (nothing could fail since `child_prepare`); the region holds its own reference, and the
/// source is write-protected (COW1).
#[inline(never)]
fn clone_attach<M: PhysMem, X: Machine>(
    c: &mut CallCtx<'_, M, X>,
    ch: kcore::aspace::VmoRef,
    region: &kcore::aspace::RegionInfo,
) {
    attach_clone_child(&mut *c.mem, ch, region);
    crate::walks::snapshot_walk(c, region.vmo, ch);
}

/// `clone_attach`'s section: the child attached under the source, the call's own reference on it given up (the region's stays), and the fence up on both,
/// all in one hold. **Opened by the child, which the call holds** (`MemAccess::fam(ch)`): the source need not be alive for the section to be the
/// family's, and a `fam(region.vmo)` for a source that went is the void, where the release finds nothing and the child stays for good (VID1 review).
/// Public only for the test that pins it (`#[doc(hidden)]`). A frame of its own (KT13).
#[doc(hidden)]
#[inline(never)]
pub fn attach_clone_child<M: PhysMem>(
    mem: &mut dyn MemAccess<M>,
    ch: kcore::aspace::VmoRef,
    region: &kcore::aspace::RegionInfo,
) {
    let f = mem.fam(ch);
    let (mm, vmos, jobs) = (f.mm, f.vmos, f.jobs);
    // (VID5: the frames staged at the prepare are kept only if the shallow plan still holds in this hold)
    vmos.child_settle(
        mm,
        jobs,
        (ch.id, region.vmo.id),
        (region.vmo_page, region.pages),
    );
    // (NR4: no section of the family ends between `clone_source`'s prepare and this attach: `clone_map` takes the target's space and its tables and ends no section
    // (`mem.end` is called only by the object-making calls and `uncommitted_gap`, before the prepare), and `fam(ch)` here is the hold `clone_source` opened; `merge_near_in` could open another family through `merge_pair`, but only for two regions of one VMO, and the fresh child is mapped nowhere else. So the
    // source cannot have changed in the way `vmo_create_child`'s gap lets it (a first entry of its own, a last one gone), no walk began, and the shape the prepare
    // paid for is the shape that applies: `child_attach_paid`'s settling and holder check are not needed here, and a change would be a bug)
    debug_assert!(
        !vmos.is_busy(region.vmo.id),
        "a clone's source began a walk between its prepare and its attach"
    );
    debug_assert!(
        vmos.snapshot_shape_kept(ch.id, region.vmo.id, region.vmo_page, region.pages),
        "a clone's source changed the shape of its SNAPSHOT between the prepare and the attach"
    );
    vmos.child_attach(
        jobs,
        ch.id,
        region.vmo.id,
        region.vmo_page,
        region.pages,
        kcore::aspace::ChildMode::Snapshot,
    );
    // (STR24: a SNAPSHOT of a region made through a File is marked as a copy of the file, as a copy's SNAPSHOT is, so that its mappings are judged as a File's are by the stranger look. Its climb ends in the hidden node it hangs under, beside the file's own node, so a touch past the file's end through it reads the snapshot's point-in-time pages, not the PAGER exception: D27's second question)
    if region.viewed {
        vmos.file_copy_mark(ch.id);
    }
    let _ = vmos.release(mm, jobs, ch.id);
    // (the fence goes up in the hold that attached the child, as `child_publish`'s)
    vmos.snapshot_fence(region.vmo.id, ch.id);
}

/// `process_clone_region`'s checks, before anything is charged: the source's region that starts at `a[2]` (the target has no region in its
/// range and room for one more), the VMO's job and the target's (V1, as `vmo_create_child` and `process_map`). The target, the region, its end,
/// and the two jobs. A frame of its own (KT13).
#[allow(clippy::arithmetic_side_effects)] // INVARIANT: a region's page count was checked when it was mapped
#[inline(never)]
fn clone_check<M: PhysMem, X: Machine>(
    c: &mut CallCtx<'_, M, X>,
    a: &[u64; 6],
    snapshot: bool,
) -> Result<CloneCall, Status> {
    clone_check_in(
        &c.objs,
        (c.handles, c.job),
        (c.procs, c.spaces),
        &mut *c.mem,
        a,
        (snapshot, true),
    )
}

/// `clone_check` without the stranger look of the V1 checks (everything else is checked: the VMO's job, a stranger's mapping of a SHARE, the hold of a range call, so a
/// refusal comes before any table is built, in the order SYSCALLS lists). A look is a budgeted walk kept in the family only while it is `More`: a plan that asked it too would
/// finish it, restart it in the next step and never leave the budget to the call that has to answer it (NR9). A frame of its own (KT13).
#[inline(never)]
fn clone_shape<M: PhysMem, X: Machine>(
    c: &mut CallCtx<'_, M, X>,
    a: &[u64; 6],
    snapshot: bool,
) -> Result<CloneCall, Status> {
    clone_check_in(
        &c.objs,
        (c.handles, c.job),
        (c.procs, c.spaces),
        &mut *c.mem,
        a,
        (snapshot, false),
    )
}

/// `clone_check` over the parts of the call's context (a frame of its own: KT13).
#[allow(clippy::arithmetic_side_effects)] // INVARIANT: a region's page count was checked when it was mapped
#[inline(never)]
fn clone_check_in<M: PhysMem>(
    objs: &kcore::object::Registry<kcore::ipc::KObj>,
    caller: (Option<&klock::htcell::HtCell>, JobId),
    (procs, spaces): (&dyn crate::Procs, &crate::Spaces),
    mem: &mut dyn MemAccess<M>,
    a: &[u64; 6],
    (snapshot, v1): (bool, bool),
) -> Result<CloneCall, Status> {
    let procs_of = clone_procs(objs, caller, a)?;
    clone_check_rest((procs, spaces), mem, procs_of, (a[2], snapshot, v1))
}

/// `clone_check_in` once the handles are resolved: the spaces held, the region, the jobs (a frame of its own: KT13).
#[inline(never)]
fn clone_check_rest<M: PhysMem>(
    (procs, spaces): (&dyn crate::Procs, &crate::Spaces),
    mem: &mut dyn MemAccess<M>,
    (spid, tpid, caller_job): (u64, u64, JobId),
    (vaddr, snapshot, v1): (u64, bool, bool),
) -> Result<CloneCall, Status> {
    // (both spaces held before their processes are asked after: P13)
    let region = clone_region_held(procs, spaces, mem, (spid, tpid), vaddr)?;
    let (target_job, vmo_job) = clone_jobs(
        procs,
        spaces,
        mem,
        (tpid, vaddr),
        &region,
        (caller_job, snapshot, v1),
    )?;
    Ok(CloneCall {
        tpid,
        vaddr,
        vmo_job,
        region,
        target_job,
        snapshot,
    })
}

/// `clone_check`'s jobs: the target's (with room for the region) and the VMO's (V1). A frame of its own (KT13).
#[inline(never)]
fn clone_jobs<M: PhysMem>(
    procs: &dyn crate::Procs,
    spaces: &crate::Spaces,
    mem: &mut dyn MemAccess<M>,
    (tpid, vaddr): (u64, u64),
    region: &kcore::aspace::RegionInfo,
    (caller_job, snapshot, v1): (JobId, bool, bool),
) -> Result<(JobId, JobId), Status> {
    let target_job = clone_room(procs, spaces, mem.ledger(), tpid, (vaddr, region.pages))?;
    let vmo_job = clone_v1(procs, mem, region, (caller_job, target_job), (snapshot, v1))?;
    Ok((target_job, vmo_job))
}

/// The source's region that starts at `vaddr`, both spaces being held first (`hold_pair`). A frame of its own (KT13).
#[inline(never)]
fn clone_region_held<M: PhysMem>(
    procs: &dyn crate::Procs,
    spaces: &crate::Spaces,
    mem: &mut dyn MemAccess<M>,
    (spid, tpid): (u64, u64),
    vaddr: u64,
) -> Result<kcore::aspace::RegionInfo, Status> {
    hold_pair(spaces, mem, (spid, tpid))?;
    clone_region_of(procs, spaces, (spid, tpid), vaddr)
}

/// The spaces of `spid` and `tpid`, which the section must name, taken now (`mem`'s section ended first). A frame of its own (KT13).
#[inline(never)]
fn hold_pair<M: PhysMem>(
    spaces: &crate::Spaces,
    mem: &mut dyn MemAccess<M>,
    (spid, tpid): (u64, u64),
) -> Result<(), Status> {
    if !spaces.holds(spid) || !spaces.holds(tpid) {
        return Err(Status::BadState);
    }
    spaces.hold_before(mem);
    Ok(())
}

/// The source's region that starts at `vaddr` (both processes running).
#[inline(never)]
fn clone_region_of(
    procs: &dyn crate::Procs,
    spaces: &crate::Spaces,
    (spid, tpid): (u64, u64),
    vaddr: u64,
) -> Result<kcore::aspace::RegionInfo, Status> {
    // (both running: each in the table and its cell not ending, asked under the holds the caller took: P3, P13)
    for pid in [spid, tpid] {
        if !procs.present(pid) || spaces.ending(pid).is_none_or(|e| e != 0) {
            return Err(Status::BadState);
        }
    }
    match spaces.get(spid).region_at_or_after(vaddr) {
        Some(region) if region.start == vaddr => Ok(region),
        _ => Err(Status::InvalidArgs),
    }
}

/// The target of a clone: its job, if it has room for `pages` pages at `vaddr`.
#[inline(never)]
fn clone_room(
    procs: &dyn crate::Procs,
    spaces: &crate::Spaces,
    jobs: &mut dyn JobsAt,
    tpid: u64,
    (vaddr, pages): (u64, u64),
) -> Result<JobId, Status> {
    let job = procs.job_of(tpid).ok_or(Status::BadState)?;
    // (the space before the ledger: `AS` comes first, so it is reached outside the ledger's closure)
    let space = spaces.get(tpid);
    jobs.at(|j| target_room((job, space), j, vaddr, pages))?;
    Ok(job)
}

/// The target of a clone of `pages` pages at `vaddr`: no region of its own in the range, and room for one more (so that the mapping cannot fail
/// for want of a region slot). The range's end.
#[allow(clippy::arithmetic_side_effects)] // INVARIANT: a region's page count was checked when it was mapped
#[inline(never)]
fn target_room(
    (job, space): (JobId, &AddressSpace),
    jobs: &Jobs,
    vaddr: u64,
    pages: u64,
) -> Result<u64, Status> {
    let end = vaddr.checked_add(pages * 4096).ok_or(Status::InvalidArgs)?;
    if space.has_region_in(vaddr, end) {
        return Err(Status::InvalidArgs);
    }
    if space.region_count() as u64 >= jobs.region_limit(job).min(abi::limits::MAX_REGIONS as u64) {
        // (the job's own limit is QUOTA; the backstop `MAX_REGIONS` is NO_MEMORY)
        return Err(
            if jobs.region_limit(job) < abi::limits::MAX_REGIONS as u64 {
                Status::Quota
            } else {
                Status::NoMemory
            },
        );
    }
    Ok(end)
}

/// The source and the target of `process_clone_region` (the source needs CLONE_FROM, the target MAP_INTO), and the caller's job.
#[inline(never)]
fn clone_procs(
    objs: &kcore::object::Registry<kcore::ipc::KObj>,
    (handles, job): (Option<&klock::htcell::HtCell>, JobId),
    a: &[u64; 6],
) -> Result<(u64, u64, JobId), Status> {
    let caller = handles.ok_or(Status::BadState)?;
    let (_, spid, _, _) = ipc::process_of(objs, caller, Handle(a[0]), ProcessRights::CLONE_FROM)?;
    let (_, tpid, _, _) = ipc::process_of(objs, caller, Handle(a[1]), ProcessRights::MAP_INTO)?;
    Ok((spid, tpid, job))
}

/// `clone_check`'s V1 checks of the region's VMO (as `vmo_create_child` for a SNAPSHOT, as `process_map` for a SHARE): the VMO's job.
#[inline(never)]
fn clone_v1<M: PhysMem>(
    procs: &dyn crate::Procs,
    mem: &mut dyn MemAccess<M>,
    region: &kcore::aspace::RegionInfo,
    (caller_job, target_job): (JobId, JobId),
    (snapshot, look): (bool, bool),
) -> Result<JobId, Status> {
    let vmos = &mut *mem.fam(region.vmo).vmos;
    let vid = region.vmo;
    let vmo_job = vmos.job_of(vid.id).ok_or(Status::BadHandle)?;
    if snapshot {
        // a fork child runs in its parent's job: the copy is charged to the source's job, which must be the target's
        if vmo_job != target_job {
            return Err(Status::AccessDenied);
        }
        // (V1, as `vmo_create_child`)
        // (the stranger look is the call's own: a plan that asked it too would finish it and restart it in the next step, so it is not left to run out of budget over and
        // over, NR9; every other refusal is decided before any table is built, as `map_plan_held` does for a map)
        if look {
            stranger_verdict(procs, vmos, vid, (0, u64::MAX), (vmo_job, false))?;
        }
    } else if vmo_job != caller_job
        && vmo_job != target_job
        && !vmos.stranger_may_map(vid.id, region.vmo_page, region.pages)
    {
        // (V1, as `process_map`: a stranger's VMO must already be paid for, unless it is a pager's, and a read-only child is untracked: OD234)
        return Err(Status::BadState);
    }
    if vmo_job != target_job && mem.fam(vid).vmos.busy_for_call(vid.id) {
        return Err(crate::refuse());
    }
    Ok(vmo_job)
}

/// What `process_clone_region` maps: the source's VMO window as it is (SHARE), or a SNAPSHOT child of it, prepared (not yet attached: the
/// call can still fail). (The VMO, its first page, and the child.) A frame of its own (KT13).
#[inline(never)]
fn clone_source<M: PhysMem>(
    (mm, vmos): (&mut kcore::Mm<M>, &mut Vmos),
    jobs: &mut dyn JobsAt,
    region: &kcore::aspace::RegionInfo,
    vmo_job: JobId,
    snapshot: Option<u64>,
) -> Result<(kcore::aspace::VmoRef, u64, Option<kcore::aspace::VmoRef>), Status> {
    use kcore::aspace::VmoError;
    let Some(uid) = snapshot else {
        return Ok((region.vmo, region.vmo_page, None));
    };
    vmos.reserve_n(2)?;
    match vmos.child_prepare_held(
        jobs,
        (region.vmo.id, region.vmo_page, region.pages),
        (vmo_job, kcore::aspace::ChildMode::Snapshot),
        uid,
    ) {
        Ok(c) => {
            // (VID5: the frames a shallow SNAPSHOT copies its source's few own pages into, if it can have them; the attach decides again)
            vmos.child_stage(
                mm,
                jobs,
                (c.id, region.vmo.id),
                (region.vmo_page, region.pages),
            );
            Ok((c, 0, Some(c)))
        }
        Err(x) => Err(match x {
            VmoError::JobMismatch => Status::AccessDenied,
            VmoError::Gone => Status::BadHandle,
            VmoError::NotCopyable => Status::NotSupported,
            VmoError::Busy => crate::refuse(),
            VmoError::NoMemory => Status::NoMemory,
            VmoError::Quota => Status::Quota,
            _ => Status::InvalidArgs,
        }),
    }
}

/// The record of the region about to be made in `target`, charged to its job (T297): the tables come after the mapping, in `clone_place`.
/// A frame of its own (KT13).
#[inline(never)]
fn clone_tables(
    space: &mut AddressSpace,
    jobs: &mut dyn JobsAt,
    _: (u64, u64, JobId, bool),
) -> Result<(), Status> {
    space.reserve_regions(jobs, 1).map_err(region_status)
}

/// The status a refused charge of a region or its tables is: QUOTA for the job's limit, NO_MEMORY for the machine's.
fn region_status(x: kcore::aspace::RegionError) -> Status {
    match x {
        kcore::aspace::RegionError::Quota => Status::Quota,
        _ => Status::NoMemory,
    }
}

/// `clone_place`'s ceiling for the region in the target (DL3, OD423) and whether the clone is refused: when the target's job `job` may not make executable memory
/// (`abi::deny::MAKE_EXEC`), a region whose ceiling has both write and execute keeps the one it has now (execute, else write), and a SHARE (`map_vmo` is the
/// source's own VMO) of a writable region is refused while another mapping of the VMO is executable, and of an executable one while another is writable. Anything
/// else is as the source has it. A frame of its own (KT13).
#[inline(never)]
fn clone_policy<M: PhysMem>(
    mem: &mut dyn MemAccess<M>,
    region: &kcore::aspace::RegionInfo,
    (job, map_vmo): (JobId, kcore::aspace::VmoRef),
) -> (Perms, bool) {
    let sealed = mem.fam(map_vmo).vmos.is_write_barred(map_vmo.id);
    let max = Perms {
        write: region.max_perms.write && !sealed,
        ..region.max_perms
    };
    // (DSC4: a region cannot be writable in a VMO sealed against writes, and `vmo_seal` is refused while one is; the check stands for a region of a VMO sealed after the clone began)
    if sealed && region.perms.write {
        return (max, true);
    }
    if mem.ledger().at(|j| j.may_make_exec(job)) {
        if region.perms.exec {
            mem.fam(map_vmo).vmos.note_exec_view(map_vmo.id);
        }
        return (max, false);
    }
    let max = if max.write && max.exec {
        if region.perms.exec {
            Perms {
                write: false,
                ..max
            }
        } else {
            Perms { exec: false, ..max }
        }
    } else {
        max
    };
    let vmos = &mut *mem.fam(map_vmo).vmos;
    let refused = map_vmo == region.vmo
        && (region.perms.write && vmos.is_exec_mapped(map_vmo.id)
            || region.perms.exec && vmos.is_write_mapped(map_vmo.id));
    // (T384: the VMO's own mark, as `map_policy`: a region executable here is refused for a VMO a job under the policy wrote, and a region writable here marks it)
    let refused = refused
        || region.perms.exec && !vmos.claim_code_exec(map_vmo.id)
        || region.perms.write && !vmos.claim_code_write(map_vmo.id);
    (max, refused)
}

/// The region mapped in `target` at `vaddr`, and then its page tables built and charged (T297: nothing can fail after a table is built, so none that was
/// reachable is ever freed again, and no walk of one is cached by a hart). On an error nothing is left. A frame of its own (KT13).
#[inline(never)]
fn clone_place<M: PhysMem>(
    aspace: &mut AddressSpace,
    mem: &mut dyn MemAccess<M>,
    region: &kcore::aspace::RegionInfo,
    (vaddr, job, map_vmo, map_page, prebuilt): (u64, JobId, kcore::aspace::VmoRef, u64, bool),
) -> Result<(), Status> {
    // (DL3: a clone is a mapping in the target, and the target's job may not make executable memory: the ceiling keeps one of write and execute, the one the region
    // has now, and a SHARE of a writable region of a VMO that is executable elsewhere, or of an executable one that is writable elsewhere, is refused)
    let (max_perms, refused) = clone_policy(mem, region, (job, map_vmo));
    let f = mem.fam(map_vmo);
    if refused {
        // (the record `clone_tables` charged for the region goes back, as a refused `map_region_obj` gives it)
        aspace.settle_regions(f.jobs);
        return Err(Status::AccessDenied);
    }
    // (a shared mapping is of the same VMO object as the source's; the copy-on-write child of a snapshot is a VMO of the kernel's own, with no object: koid 0)
    let koid = if map_vmo == region.vmo {
        region.koid
    } else {
        0
    };
    if let Err(x) = aspace.map_region_obj(
        f.vmos,
        vaddr,
        region.pages,
        (map_vmo, koid, map_page),
        (region.perms, max_perms),
    ) {
        aspace.settle_regions(f.jobs);
        return Err(match x {
            kcore::aspace::RegionError::TooMany => Status::NoMemory,
            kcore::aspace::RegionError::Quota => Status::Quota,
            // (NR6, as `map_region_made`)
            kcore::aspace::RegionError::Held => crate::refuse(),
            _ => Status::InvalidArgs,
        });
    }
    // (STR7: a clone that shares the VMO of a mapping made from a view is one too, counted by its own entry: the original's space may end first)
    if region.viewed && map_vmo == region.vmo {
        aspace.set_viewed(f.vmos, vaddr);
    }
    // (DL3: the clone of a mapping that was writable was writable too, whatever it is now)
    if region.written {
        aspace.note_written(vaddr);
    }
    if !prebuilt {
        let geo = f.vmos.large_geo(map_vmo.id, vaddr, region.pages, map_page);
        if let Err(x) = aspace.reserve_tables_geo(f.mm, f.jobs, job, vaddr, region.pages, geo) {
            let _ = aspace.unmap_region(f.mm, f.vmos, f.jobs, vaddr);
            return Err(region_status(x));
        }
    }
    Ok(())
}

/// `process_clone_region`'s mapping in the target, with the page-table charge's records (KT9: their room before the mapping); on a failure the
/// child (if any) goes and the charge is credited. A frame of its own (KT13).
#[inline(never)]
fn clone_map<M: PhysMem, X: Machine>(
    c: &mut CallCtx<'_, M, X>,
    tpid: u64,
    region: &kcore::aspace::RegionInfo,
    (vaddr, end, target_job, prebuilt): (u64, u64, JobId, bool),
    (map_vmo, map_page, child): (kcore::aspace::VmoRef, u64, Option<kcore::aspace::VmoRef>),
) -> Result<(), Status> {
    let CallCtx {
        procs,
        mem,
        spaces,
        machine,
        ..
    } = c;
    let tjob = procs.job_of(tpid).ok_or(Status::BadState)?;
    let target = spaces.get_mut(tpid);
    target.set_region_limit(mem.ledger().at(|j| j.region_limit(tjob)));
    // (a refusal left by an earlier call is not this one's: only a range a REPLACE reserves posts the need to wait for it)
    target.take_refused_by();
    let undo = |mem: &mut dyn MemAccess<M>| {
        if let Some(c) = child {
            let f = mem.fam(c);
            let _ = f.vmos.release(f.mm, f.jobs, c.id);
        }
    };
    // (the region's record and its page tables, charged to the target's job now: T297)
    if let Err(x) = clone_tables(
        &mut *target,
        mem.ledger(),
        (vaddr, region.pages, target_job, prebuilt),
    ) {
        undo(&mut **mem);
        return Err(x);
    }
    if let Err(x) = clone_place(
        &mut *target,
        mem,
        region,
        (vaddr, target_job, map_vmo, map_page, prebuilt),
    ) {
        undo(&mut **mem);
        // (NR6: a range a REPLACE reserves: the need to wait for its end is posted (`take_refused_by` is 0 for every other refusal), and the kernel makes the call again)
        post_held(&mut **machine, &mut *target, tpid);
        return Err(x);
    }
    target.merge_near_in(mem, vaddr, end);
    Ok(())
}

/// How many leaves of a VMO's page index one slice of `process_map_info`'s count of committed pages visits (T208, KW1: the leaves that exist, 64 pages each, so
/// a slice is at most `MAP_INFO_SLICE_LEAVES * 64` pages and a few thousand slot reads; the call runs as many slices as the mapping has leaves, with a switch point
/// between them).
pub const MAP_INFO_SLICE_LEAVES: usize = 64;

/// `process_map_info` under way (T208): what the first section found, and where the count of committed pages stands. The kernel runs `map_info_begin`, then
/// `map_info_count` until it says it is done (a switch point between them, no lock held), then `map_info_finish`; `proc_call` runs the three in one go (the host
/// tests').
#[derive(Debug, Clone, Copy, Default)]
pub struct MapInfoCall {
    /// The record so far: everything but the committed pages.
    record: abi::info::MapInfo,
    /// The base of the next mapping, or 0 (`a1`).
    next: u64,
    /// The caller's buffer and `size` (checked to be 8 to 4096), as the call was given them.
    buf: u64,
    size: u64,
    /// The VMO store id and the window of its pages the mapping shows: the count goes from `at` to `end`.
    vmo: kcore::aspace::VmoRef,
    at: u64,
    end: u64,
}

/// The base of the first region at or above `va`, or 0 (`process_map_info`'s "next"). A frame of its own (KT13).
#[inline(never)]
fn next_region_start(space: &kcore::aspace::AddressSpace, va: u64) -> u64 {
    space.region_at_or_after(va).map_or(0, |n| n.start)
}

/// `process_map_info`'s first section: the handle (INSPECT), `size`, and the record of the region at or after `a[1]` in the target (every word but the committed
/// pages). The target's space is read, so the caller holds it (`call_spaces`: the target's alone). A frame of its own (KT13).
#[allow(clippy::arithmetic_side_effects)] // INVARIANT: a region's pages were checked when it was mapped
#[inline(never)]
pub fn map_info_begin<M: PhysMem, X: Machine>(
    c: &mut impl AsCall<M, X>,
    a: &[u64; 6],
    call: &mut MapInfoCall,
) -> Result<(), Status> {
    let c = &mut c.call();
    // (a section of its own: what an earlier one of the call left open is let go, as the kernel's new session holds nothing; OSP4 part 2)
    c.end();
    let CallCtx {
        objs,
        handles,
        procs,
        spaces,
        ..
    } = c;
    let (vaddr, buf, size) = (a[1], a[2], a[3]);
    let tpid = target_with(objs, *handles, a[0], Rights::INSPECT)?;
    // (the record's size, before the pointer is looked at: "Versioned records")
    if !(abi::map_info::MIN_BYTES..=abi::map_info::MAX_BYTES).contains(&size) {
        return Err(Status::InvalidArgs);
    }
    if !procs.present(tpid) || !spaces.holds(tpid) {
        return Err(Status::BadState);
    }
    let space = spaces.get(tpid);
    call.buf = buf;
    call.size = size;
    map_info_record(space, vaddr, call);
    Ok(())
}

/// `map_info_begin`'s record of the region at or after `vaddr` in `space`, into `call` (nothing if there is none). A frame of its own (KT13).
#[allow(clippy::arithmetic_side_effects)] // INVARIANT: a region's pages were checked when it was mapped
#[inline(never)]
fn map_info_record(space: &kcore::aspace::AddressSpace, vaddr: u64, call: &mut MapInfoCall) {
    let Some(r) = space.region_at_or_after(vaddr) else {
        return;
    };
    let len = r.pages * 4096;
    let bits = |p: Perms| u64::from(p.read) | u64::from(p.write) << 1 | u64::from(p.exec) << 2;
    call.next = next_region_start(space, r.start + len);
    let m = &mut call.record;
    (m.base, m.length) = (r.start, len);
    (m.perms, m.max_perms) = (bits(r.perms), bits(r.max_perms));
    (m.vmo_koid, m.vmo_offset) = (r.koid, r.vmo_page * 4096);
    if space.region_is_large(r.start) {
        m.flags |= abi::map_info_flags::LARGE;
    }
    if m.perms == 0 {
        m.flags |= abi::map_info_flags::GUARD;
    }
    // (the committed pages are the record's last word: a caller whose buffer stops before it, `size` of 56 or less, is not given it, and the call counts
    // nothing: the C library's walk of its regions for `fork` asks for six words and pays for none of this)
    (call.vmo, call.at, call.end) = (r.vmo, r.vmo_page, r.vmo_page + r.pages);
    if call.size <= abi::info::MapInfo::BYTES as u64 - 8 {
        call.at = call.end;
    }
}

/// One slice of the count of committed pages: at most `MAP_INFO_SLICE_LEAVES` leaves of the VMO's page index (under the VMO family's lock alone), added to
/// the record. Whether the count is done. The VMO may have been freed since the last slice (its mapping was unmapped meanwhile): its id names no VMO of its uid again
/// (CNT1, VID2), and the count ends with what it had. A frame of its own (KT13).
#[inline(never)]
pub fn map_info_count<M: PhysMem>(c: &mut impl crate::WithMem<M>, call: &mut MapInfoCall) -> bool {
    // (a section of its own: what an earlier one of the call left open is let go, as the kernel's new session holds nothing; OSP4 part 2)
    c.mem_mut().end();
    if call.at >= call.end {
        return true;
    }
    let f = c.mem_mut().fam(call.vmo);
    match f
        .vmos
        .committed_slice(call.vmo.id, (call.at, call.end), MAP_INFO_SLICE_LEAVES)
    {
        Some((n, next)) => {
            call.record.committed_pages = call.record.committed_pages.saturating_add(n);
            call.at = next;
        }
        None => call.at = call.end,
    }
    call.at >= call.end
}

/// The last section: the record's first `min(size, 64)` bytes are written to the caller's buffer, and the call answers the base of the next mapping and the bytes
/// written. A bad buffer is INVALID_ARGS and changes nothing. A frame of its own (KT13).
#[inline(never)]
pub fn map_info_finish<M: PhysMem, X: Machine>(
    c: &mut impl AsCall<M, X>,
    call: &MapInfoCall,
) -> Result<(Option<u64>, Option<u64>), Status> {
    let c = &mut c.call();
    // (a section of its own: what an earlier one of the call left open is let go, as the kernel's new session holds nothing; OSP4 part 2)
    c.end();
    let CallCtx {
        mem, pid, spaces, ..
    } = c;
    let bytes = call.record.to_bytes();
    let n = bytes.len().min(call.size as usize);
    let out = bytes.get(..n).ok_or(Status::InvalidArgs)?;
    if !spaces.holds(*pid) {
        return Err(Status::BadState);
    }
    // (the refusal carrier is the copy's need, which the kernel waits for and then makes the call again: the call has changed nothing)
    kcore::usercopy::copy_to_user_in(&mut spaces.of(*pid), mem, call.buf, out).map_err(|e| {
        if e == crate::refuse() {
            e
        } else {
            Status::InvalidArgs
        }
    })?;
    Ok((Some(call.next), Some(n as u64)))
}

/// `proc_call`'s `nr::PROCESS_MAP_INFO` without a switch point between the slices (the host tests'; the kernel runs the sections apart, with one between). A frame of
/// its own (KT13).
#[inline(never)]
fn process_map_info<M: PhysMem, X: Machine>(
    a: &[u64; 6],
    c: &mut CallCtx<'_, M, X>,
) -> Result<(Option<u64>, Option<u64>), Status> {
    let mut call = MapInfoCall::default();
    map_info_begin(c, a, &mut call)?;
    while !map_info_count(c, &mut call) {}
    map_info_finish(c, &call)
}

/// `proc_call`'s `nr::PROCESS_SYNC_ICACHE(process, vaddr, length)` (T208; a frame of its own: KT13): the caller wrote code through one mapping and will run it through another;
/// every hart that ran the target's space fences its instruction fetches (`Machine::icache_sync_space`). Rights: MAP_INTO (the right that lets the caller make
/// memory of the target executable: AC2). Errors, in order: BAD_HANDLE, WRONG_TYPE, ACCESS_DENIED; BAD_STATE (the process has ended); INVALID_ARGS (`length` 0, or the
/// range not inside the user half). The range need not be mapped (the fence is the hart's, not the page's) and is not changed: constant work.
#[inline(never)]
fn process_sync_icache<M: PhysMem, X: Machine>(
    a: &[u64; 6],
    c: &mut CallCtx<'_, M, X>,
) -> Result<(Option<u64>, Option<u64>), Status> {
    let CallCtx {
        objs,
        handles,
        procs,
        machine,
        ..
    } = c;
    let tpid = map_target(objs, *handles, a[0])?;
    // (OMM3: the target's space a walker's share from its header, PT2, and its end read from the cell with no lock, P3)
    let cell = procs.space_of(tpid).ok_or(Status::BadState)?;
    if cell.ending() != 0 {
        return Err(Status::BadState);
    }
    if !in_user_range(a[1], a[2]) {
        return Err(Status::InvalidArgs);
    }
    machine.icache_sync_space(&cell);
    Ok((None, None))
}

/// `proc_call`'s `nr::MEMORY_PRESSURE_CREATE` (T320, OD236 (4); a frame of its own: KT13): a memory-pressure object at the level the machine is at now, for a
/// holder of the root resource (MANAGE). BAD_HANDLE, WRONG_TYPE, ACCESS_DENIED from the handle; QUOTA or NO_MEMORY as any object's creation; nothing changes
/// on an error.
#[inline(never)]
fn memory_pressure_create<M: PhysMem, X: Machine>(
    a: &[u64; 6],
    c: &mut PCtx<'_, M, X>,
) -> Result<(Option<u64>, Option<u64>), Status> {
    let PCtx {
        objs,
        procs,
        me,
        mem,
        ..
    } = c;
    let jobs = mem.ledger();
    let caller = procs.get(me).ok_or(Status::BadState)?;
    ipc::resource_of(objs, &caller.handles, Handle(a[0]))?;
    // (AC4: the job `a[1]` names pays for the object, and its policy may forbid pressure objects)
    let payer = crate::payer_admit(
        objs,
        &caller.handles,
        caller.job,
        jobs,
        (a[1], abi::deny::PRESSURE),
    )?;
    let level = jobs.at(|j| j.pressure_shown());
    ipc::pressure_object_create_in(
        objs,
        caller.handles.held_mut(),
        level,
        &mut ipc::Quota::new(jobs, payer),
    )
    .map(|h| (Some(h.0), None))
}

/// `proc_call`'s `nr::RESOURCE_SWAP` (T323, OD253; a frame of its own: KT13): the swap resource, a child of the root resource, for a holder of the root resource
/// (MANAGE): the handle carries `Rights::RESOURCE`. BAD_HANDLE, WRONG_TYPE (not the root resource), ACCESS_DENIED (no MANAGE) from the handle; QUOTA or
/// NO_MEMORY as any object's creation; nothing changes on an error.
#[inline(never)]
fn resource_swap<M: PhysMem, X: Machine>(
    a: &[u64; 6],
    c: &mut CallCtx<'_, M, X>,
) -> Result<(Option<u64>, Option<u64>), Status> {
    let CallCtx {
        objs,
        handles,
        job,
        mem,
        ..
    } = c;
    let caller = handles.ok_or(Status::BadState)?;
    ipc::resource_of(objs, caller, Handle(a[0]))?;
    // (AC4: the job `a[1]` names pays for the object; the swap resource is made only from the root resource, so it has no bit in the creation policy: an
    // unpoliced charge, T329)
    let job = ipc::payer_of(objs, caller, *job, a[1])?;
    let payer = Payer::unpoliced(job);
    // (OMM3: the object made the hot way under the caller's `HT` and a pin, `ipc::hot::swap_object_create`, or the full path's when the hot one cannot)
    crate::iodomain::make_object(
        objs,
        &mut crate::Handles::new(caller),
        mem.ledger(),
        |v, t, room, jobs| ipc::hot::swap_object_create(v, t, room, payer, jobs),
        ipc::swap_object_create_in,
        payer,
    )
    .0
    .map(|h| (Some(h.0), None))
}

/// `proc_call`'s `nr::PROCESS_SELF` (a frame of its own: KT13).
#[allow(clippy::arithmetic_side_effects, clippy::expect_used)]
// INVARIANT: vaddr + length and offset + length were checked with checked_add against the user limit and the VMO's size; room in the handle table was checked before the insert of another view of the process
#[inline(never)]
fn process_self<M: PhysMem, X: Machine>(
    c: &mut PCtx<'_, M, X>,
) -> Result<(Option<u64>, Option<u64>), Status> {
    let PCtx {
        objs,
        procs,
        me,
        mem,
        ..
    } = c;
    let jobs = mem.ledger();
    let me = *me;
    let p = procs.get(&me).ok_or(Status::BadState)?;
    let rights = Rights::PROCESS_SELF;
    if p.handles.held_ref().room() < 1 {
        return Err(Status::Quota);
    }
    if p.handles.held_mut().reserve(1).is_err() {
        return Err(Status::NoMemory);
    }
    // A process its parent created has a kill-on-close object (the parent's handle to it); the child's own view must not be
    // another reference to *that* object, or the parent closing its handle would never destroy it and the child would not
    // be killed (review 2026-11-14). Such a child gets a separate view object; the view is only ever held by the child.
    let own = p.obj().filter(|&o| objs.is_alive(o));
    let kill_on_close = own.is_some_and(|o| ipc::process_kill_on_close(objs, o));
    match own.filter(|_| !kill_on_close) {
        Some(obj) => {
            // another view of the same process object
            objs.retain(obj);
            let h = p
                .handles
                .held_mut()
                .insert(objs, obj, rights)
                .expect("room was checked");
            Ok((Some(h.0), None))
        }
        None => self_view(objs, p, jobs, (me, rights), own.is_none()).map(|h| (Some(h), None)),
    }
}

/// `process_self`'s separate view object of process `me` (`p`), with `rights` (`first`: the process has no object of its own yet, and this one
/// becomes it). A frame of its own (KT13).
#[inline(never)]
fn self_view(
    objs: &mut Kobjs,
    p: &Process,
    jobs: &mut dyn JobsAt,
    (me, rights): (u64, Rights),
    first: bool,
) -> Result<u64, Status> {
    let job = p.job;
    // (a view of the caller's own process, which no creating call makes: an unpoliced charge, T329)
    let (h, obj) = ipc::process_object_create_in(
        objs,
        p.handles.held_mut(),
        me,
        false,
        &mut ipc::Quota::new(jobs, Payer::unpoliced(job)),
    )?;
    // narrow the default rights: a self handle cannot be sent away (a table whose last free slot is on its last
    // generation refuses the replace: give the new object back)
    let h = match p.handles.held_mut().replace(objs, h, rights) {
        Ok(h) => h,
        Err(e) => {
            let _ = p.handles.held_mut().close(objs, h);
            return Err(e);
        }
    };
    ipc::process_set_clock(objs, obj, p.clock);
    if first {
        p.set_obj(obj);
    }
    Ok(h.0)
}
