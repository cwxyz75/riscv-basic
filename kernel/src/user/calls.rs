//! The process, thread and job syscalls that need the scheduler (what the pure half in `ksys` decides, the kernel carries out).

use super::*;
use kcore::mapwalk::WalkStep;
use kcore::vmofam::MemAccess;

// ---------------------------------------------------------------------------
// Process syscalls (S3c-2a). They touch two processes (the caller and a target), so they
// work in short interrupts-off steps that never hold both at once.

pub(super) fn bad(s: Status) -> Reply {
    Err((s, None, None))
}

/// The process, thread, job and pager calls. A thin dispatcher: every arm is a function of its own that is never inlined here, so the
/// frame on the stack of a call is that call's own and not the largest of all of them (KT13, T172: folded together the dispatcher was a
/// 4.3 KiB frame under every one of these calls, and `process_kill`'s teardown and wakes went below it, the deepest path of the suite).
pub(super) fn process_call(n: usize, a: [u64; 6]) -> Reply {
    match n {
        nr::PROCESS_CREATE => process_create(a),
        nr::JOB_SET_SCHED => job_set_sched(a),
        nr::THREAD_SET_SCHED => thread_set_sched(a),
        nr::JOB_KILL => job_kill(a),
        nr::MEMORY_PRESSURE_CREATE
        | nr::RESOURCE_SWAP
        | nr::PROCESS_SELF
        | nr::PROCESS_SYNC_ICACHE
        | nr::VMO_CREATE_CHILD
        | nr::PROCESS_CLONE_HANDLES
        | nr::OBJECT_GET_INFO
        | nr::OBJECT_SET_NAME => process_table_call(n, a),
        nr::PROCESS_MAP | nr::PROCESS_CLONE_REGION => process_map_call(n, a),
        nr::PROCESS_MAP_INFO => map_info_call(a),
        nr::PROCESS_UNMAP => process_unmap_call(a),
        nr::PROCESS_PROTECT => process_protect_call(n, a),
        nr::VMO_DECOMMIT | nr::VMO_SET_SIZE => vmo_range_call(n, a),
        _ => process_call_more(n, a),
    }
}

/// `process_call`'s second half (a frame of its own: each arm passes the arguments by value, and a frame holds one copy per arm, KT13).
#[inline(never)]
fn process_call_more(n: usize, a: [u64; 6]) -> Reply {
    match n {
        nr::PROCESS_START => process_start(a),
        nr::PROCESS_KILL => process_kill(a),
        nr::PROCESS_SUSPEND => process_stop(a, true),
        nr::PROCESS_RESUME => process_stop(a, false),
        nr::THREAD_SPAWN => thread_spawn(a),
        nr::THREAD_INTERRUPT => thread_interrupt(a),
        _ => process_call_rest(n, a),
    }
}

/// `process_call`'s exception, pager and thread-state calls.
#[inline(never)]
fn process_call_rest(n: usize, a: [u64; 6]) -> Reply {
    match n {
        nr::PROCESS_EXCEPTION_CHANNEL => exception_channel_call(a, false),
        nr::JOB_EXCEPTION_CHANNEL => exception_channel_call(a, true),
        nr::EXCEPTION_RESUME => exception_resume_call(a),
        nr::PAGER_CREATE => pager_create_call(a),
        nr::PAGER_SUPPLY => pager_supply_call(a),
        nr::PAGER_FAIL => pager_fail_call(a),
        nr::SWAP_ATTACH => swap_attach_call(a),
        nr::SWAP_DONE => swap_done_call(a),
        nr::PAGER_QUERY_DIRTY => pager_query_dirty_call(a),
        nr::PAGER_WRITEBACK_BEGIN => pager_writeback_begin_call(a),
        nr::PAGER_WRITEBACK_DONE => pager_writeback_done_call(a),
        nr::THREAD_SUSPEND => thread_suspend_call(a),
        nr::THREAD_RESUME => thread_resume_call(a),
        nr::THREAD_READ_STATE => thread_state_call(a, false),
        nr::THREAD_WRITE_STATE => thread_state_call(a, true),
        _ => bad(Status::BadSyscall),
    }
}

/// What the process calls of `ksys` need of this machine.
/// The machine under `ksys`. CPU times (AB6) are read **before** the memory lock is taken (the scheduler's tables come before it in the lock order)
/// and kept here for the call to look up.
#[derive(Default)]
pub(super) struct KernelMachine {
    cpu: kcore::chunkvec::ChunkVec<(kcore::sched::Tid, u64)>, // (one per thread of a process: in blocks of at most the stated order, OD227 point 7)
    current: u64,
    current_tid: kcore::sched::Tid,
    /// The scheduling state of the one thread the THREAD topic asks about (the caller's own for handle 0), read with the CPU times (AC5).
    sched: Option<(kcore::sched::Tid, ksys::SchedReading)>,
    /// `read_cpu` found no memory for the list: the call is NO_MEMORY (T150).
    no_memory: bool,
    /// A thread's display name (OF6), which lives in the thread's record (atomics, read and written with no lock since TTB1): for the NAME
    /// topic the name of the thread asked about, read with the CPU times (`read_cpu`); for `object_set_name` the name the call gave a thread, written to the record
    /// after the call has dropped the memory locks (`process_table_locked`). **For display only (NM1).**
    ///
    /// Or (T335 C, `ksys::walks`; the calls that make a SNAPSHOT never name a thread) the SNAPSHOT the call's section made, whose walk over the source's
    /// mappings the call runs a space at a time after the section (`snapshot_run`), before it answers (`Machine::defer_snapshot`). One field for the
    /// two, so the record, which every call's frame holds, does not grow (KT13).
    after: After,
}

/// What a call leaves its `KernelMachine` to do after its section (`KernelMachine::after`).
#[derive(Default, Clone, Copy)]
enum After {
    #[default]
    Nothing,
    /// A thread's display name: the one read for the NAME topic, or the one `object_set_name` gave (written to the scheduler after the section).
    Label(kcore::sched::Tid, kcore::name::DisplayName),
    /// The SNAPSHOT `(source, child)` whose walk is owed.
    Snapshot(u64, u64),
}

impl KernelMachine {
    /// The thread's display name the call read or gave, if any.
    fn label(&self) -> Option<(kcore::sched::Tid, kcore::name::DisplayName)> {
        match self.after {
            After::Label(t, n) => Some((t, n)),
            _ => None,
        }
    }

    /// The SNAPSHOT whose walk the call's section left (taken).
    fn take_snapshot(&mut self) -> Option<(u64, u64)> {
        match self.after {
            After::Snapshot(s, c) => {
                self.after = After::Nothing;
                Some((s, c))
            }
            _ => None,
        }
    }
}

impl Drop for KernelMachine {
    #[allow(clippy::panic)] // INVARIANT: every path that makes a SNAPSHOT takes its walk (`take_snapshot`); one that did not would leave the source and the child fenced for good, a kernel bug the first run finds
    fn drop(&mut self) {
        // (a SNAPSHOT's walk left here and never run would leave its source and child fenced for good)
        assert!(
            !matches!(self.after, After::Snapshot(..)),
            "a SNAPSHOT's walk was left in the machine and never run"
        );
    }
}

impl KernelMachine {
    /// For `object_get_info`'s THREAD and PROCESS topics (AC5): the CPU time of every thread the call may be asked about, and the scheduling state of
    /// the thread the THREAD topic names. The list is user-driven (as long as the process has threads), so its memory is reserved first and a refusal
    /// is NO_MEMORY (`no_memory`), not the allocation-error panic (class R, T150). A handle the call will refuse reads nothing (the call says why).
    fn read_cpu(&mut self, s: &UserState, me: u64, a: [u64; 6]) {
        let Some(caller) = s.procs.get(&me) else {
            return;
        };
        let h = abi::Handle(a[0]);
        match a[1] {
            // (OF6: the NAME topic of handle 0 names the calling thread too)
            abi::info::NAME if a[0] == 0 => {
                let tid = thread::current();
                self.current_tid = tid;
                if let Some(n) = thread::user_name(tid) {
                    self.after = After::Label(tid, n);
                }
            }
            abi::info::NAME => self.read_thread_label(s, &caller.handles, h),
            abi::info::THREAD if a[0] == 0 => {
                let tid = thread::current();
                self.current = thread::cpu_ns(tid);
                self.current_tid = tid;
                self.sched = sched_of(s, tid).map(|r| (tid, r));
            }
            abi::info::THREAD => self.read_thread(s, &caller.handles, h),
            abi::info::PROCESS => self.read_process(s, &caller.handles, h),
            _ => {}
        }
    }

    /// `read_cpu` for a thread handle: its CPU time and scheduling state, if it lives. A frame of its own (KT13).
    #[inline(never)]
    fn read_thread(&mut self, s: &UserState, handles: &dyn kcore::hview::Lookup, h: Handle) {
        let Ok((obj, pid, ..)) = ipc::thread_cpu_info(&s.reg, handles, h, Rights::INSPECT) else {
            return;
        };
        let tid = ipc::thread_object_tid(&s.reg, obj)
            .filter(|t| s.procs.get(&pid).is_some_and(|p| p.live_tids.contains(t)));
        if let Some(t) = tid {
            if !self.room(1) {
                return;
            }
            self.cpu.push((t, thread::cpu_ns(t)));
            self.sched = sched_of(s, t).map(|r| (t, r));
        }
    }

    /// `read_cpu` for the NAME topic on a handle: the display name of the thread it names, if it names a live one. A frame of its own (KT13).
    #[inline(never)]
    fn read_thread_label(&mut self, s: &UserState, handles: &dyn kcore::hview::Lookup, h: Handle) {
        let Ok((obj, pid, ..)) = ipc::thread_cpu_info(&s.reg, handles, h, Rights::INSPECT) else {
            return;
        };
        let tid = ipc::thread_object_tid(&s.reg, obj)
            .filter(|t| s.procs.get(&pid).is_some_and(|p| p.live_tids.contains(t)));
        if let Some(t) = tid {
            if let Some(n) = thread::user_name(t) {
                self.after = After::Label(t, n);
            }
        }
    }

    /// `read_cpu` for a process handle: the CPU time of each of its live threads. A frame of its own (KT13).
    #[inline(never)]
    fn read_process(&mut self, s: &UserState, handles: &dyn kcore::hview::Lookup, h: Handle) {
        let Ok((pid, ..)) = ipc::process_cpu_info(&s.reg, handles, h, Rights::INSPECT) else {
            return;
        };
        if let Some(p) = s.procs.get(&pid) {
            if !self.room(p.live_tids.len()) {
                return;
            }
            for &t in p.live_tids.iter() {
                self.cpu.push((t, thread::cpu_ns(t)));
            }
        }
    }

    /// Room in the list for `n` more times; `false` (and `no_memory`) when the heap refuses.
    #[inline(never)] // (the reservation's error stays out of `read_cpu`'s frame, KT13)
    fn room(&mut self, n: usize) -> bool {
        let ok = self.cpu.try_reserve(n).is_ok();
        self.no_memory |= !ok;
        ok
    }
}

/// A live thread's base and effective priority and its flags (the THREAD topic, AC5), read under the object lock and before the memory locks, as
/// the THREAD topic read them; `None` for a thread the scheduler has forgotten.
fn sched_of(s: &UserState, tid: kcore::sched::Tid) -> Option<ksys::SchedReading> {
    let base = thread::priority_of(tid)?;
    Some(ksys::SchedReading {
        base,
        effective: thread::effective_priority_of(tid).unwrap_or(base),
        flags: s
            .with_part(tid, |p| {
                p.sched_flags.load(core::sync::atomic::Ordering::Relaxed)
            })
            .unwrap_or(0),
    })
}

impl ksys::Machine for KernelMachine {
    fn now_ns(&self) -> u64 {
        thread::now_ns()
    }
    fn shootdown_batch(
        &mut self,
        cell: &klock::aslock::AsCell,
        batch: &kcore::unmapbatch::UnmapBatch,
        remote: bool,
    ) -> usize {
        crate::smp::flush_space(cell, batch, remote)
    }
    fn icache_sync(&mut self, pages: u64) {
        crate::smp::icache_sync(pages);
    }
    fn icache_sync_space(&mut self, cell: &klock::aslock::AsCell) {
        crate::smp::icache_sync_space(cell);
    }
    fn skip_shootdown(&self, call: usize) -> bool {
        (call == nr::VMO_DECOMMIT && cfg!(feature = "fault-decommit-no-shootdown"))
            || (call == nr::PROCESS_PROTECT && cfg!(feature = "fault-protect-no-shootdown"))
    }
    fn skip_cow_protect(&self) -> bool {
        cfg!(feature = "fault-skip-cow-protect")
    }
    fn thread_cpu_ns(&self, tid: kcore::sched::Tid) -> u64 {
        // (the list is in thread order, as `read_process` read the process's set: a search (by blocks, then within one), not a walk from the start, so
        // the PROCESS topic's sum over its threads is not quadratic in them, KW1)
        let at = self.cpu.partition_point(|(t, _)| *t < tid);
        self.cpu
            .get(at)
            .filter(|(t, _)| *t == tid)
            .map_or(0, |(_, ns)| *ns)
    }
    fn current_thread_cpu_ns(&self) -> u64 {
        self.current
    }
    fn process_clock_ns(&self, tag: kcore::cpuclock::ClockTag) -> Option<u64> {
        thread::cpu_source().process_cpu(tag) // (the accounts were brought up to date before the read, with the threads' own)
    }
    fn current_tid(&self) -> kcore::sched::Tid {
        self.current_tid
    }
    fn thread_name(&self, tid: kcore::sched::Tid) -> Option<kcore::name::DisplayName> {
        // (read before the memory locks, `read_cpu`: the scheduler's lock is not taken under them)
        self.label().filter(|(t, _)| *t == tid).map(|(_, n)| n)
    }
    fn set_thread_name(&mut self, tid: kcore::sched::Tid, name: kcore::name::DisplayName) -> bool {
        // (written after the call, `process_table_locked`, for the same reason)
        self.after = After::Label(tid, name);
        true
    }
    fn defer_snapshot(&mut self, (source, child): (u64, u64)) -> bool {
        self.after = After::Snapshot(source, child);
        true
    }
    fn thread_sched(&self, tid: kcore::sched::Tid) -> Option<ksys::SchedReading> {
        self.sched.filter(|(t, _)| *t == tid).map(|(_, r)| r)
    }
    fn harts_online(&self) -> u64 {
        crate::smp::online() as u64
    }
    fn job_cpu_ns(&self, job: kcore::job::JobId) -> u64 {
        thread::job_sched().cpu(job.index())
    }
    fn job_rt_used(&self, job: kcore::job::JobId) -> u64 {
        thread::job_sched().rt_used(job.index(), crate::timer::now_ns())
    }
    fn random_below(&mut self, n: u64) -> u64 {
        // (a pool that is not seeded yet gives nothing: the placement is then the first fit, which is still a valid place)
        crate::entropy::placement_below(n)
    }
}

/// `process_map_info` (T208): the record of the mapping at or after an address, with the count of its committed pages made in slices (KW1). Three kinds of section, each
/// under the locks it needs and no lock between them: the first resolves the handle and reads the target's space (its `AS` lock alone, T335); each
/// slice counts at most `MAP_INFO_SLICE_LEAVES` leaves of the VMO's page index under its family's lock alone, and is followed by a switch point (`irq::window`);
/// the last writes the record to the caller's buffer under the caller's space lock. A mapping unmapped between slices ends the count with what it had (the VMO's id
/// is never valid again): the answer is a statistic and is not one instant's.
#[inline(never)]
fn map_info_call(a: [u64; 6]) -> Reply {
    fn section<R>(
        own: impl FnOnce(&UserState, u64) -> Result<AsLocks, Status>,
        f: impl FnOnce(&mut ksys::PCtx<'_, kmem::DirectMap, KernelMachine>) -> R,
    ) -> Result<R, Status> {
        locked_state(|s| -> Result<R, Status> {
            let me = caller_pid(s)?;
            let mut held = own(s, me)?;
            Ok(run(s, me, &mut held, f))
        })
    }
    // (the context in a frame of its own: the spaces' record is the section's)
    #[inline(never)]
    fn run<R>(
        s: &mut UserState,
        me: u64,
        held: &mut AsLocks,
        f: impl FnOnce(&mut ksys::PCtx<'_, kmem::DirectMap, KernelMachine>) -> R,
    ) -> R {
        let mut machine = KernelMachine::default();
        let mut mem = crate::vmofam::Session::call();
        let mut ctx = ksys::PCtx {
            objs: kcore::ipc::Kobjs::new(&mut s.reg, &mut s.sec),
            procs: &mut s.procs,
            spaces: held,
            me,
            mem: &mut mem,
            machine: &mut machine,
        };
        f(&mut ctx)
    }
    let mut call = ksys::MapInfoCall::default();
    // (the first section: the handle resolved first, then the target's space alone, T335; the copy-on-write sync is the call's tail's, which every call runs)
    let begun = section(
        |s, me| Ok(AsLocks::of_call(s, me, nr::PROCESS_MAP_INFO, &a)),
        |ctx| ksys::map_info_begin(ctx, &a, &mut call),
    );
    if let Ok(Err(e)) | Err(e) = begun {
        return bad(e);
    }
    loop {
        match section(
            |_, _| Ok(AsLocks::none()),
            |ctx| ksys::map_info_count(ctx, &mut call),
        ) {
            Ok(true) => break,
            Ok(false) => irq::window(), // (the switch point: nothing is held)
            Err(e) => return bad(e),
        }
    }
    match section(
        |s, me| Ok(AsLocks::one(s, me)),
        |ctx| ksys::map_info_finish(ctx, &call),
    ) {
        Ok(Ok((a1, a2))) => Ok((a1, a2)),
        Ok(Err(e)) | Err(e) => bad(e),
    }
}

/// The kind of memory session a walk's visit runs in: a call's (a pager need goes to the store's slot) or a local one (the sweeps', the copy sync's).
#[derive(Clone, Copy)]
enum VisitKind {
    Call,
    Local,
}

/// One visit of a walk over a VMO's mappings (T335 A, C, E; the reclaim and swap sweeps' aging and unmapping), with **no object lock** (OSP5 item 3,
/// INVARIANTS PT2): the owner's cell found in the process table's index with no lock (`AsLocks::of`: a walker's share, which the owner's teardown waits
/// for before it vacates the cell), its `AS` lock, then the family's (`f`'s memory session), asked once the `AS` lock is held whether the owner is still
/// in the table (`super::Index`: a process removed before is skipped, as the object lock's look skipped it), the change and the shootdown of the harts
/// that ran the space before the locks go (TLB2). Interrupts are off for the section, as they were under the object lock. Nothing else of the object
/// lock's is read: the visit is the owner's space and the family's pages. A frame of its own (KT13).
#[inline(never)]
fn visit_section<R>(
    owner: u64,
    kind: VisitKind,
    f: impl FnOnce(
        (&super::Index, &mut ksys::Spaces),
        &mut dyn MemAccess<kmem::DirectMap>,
        &mut KernelMachine,
    ) -> R,
) -> R {
    let was = irq::save_and_disable();
    let mut machine = KernelMachine::default();
    let mut held = AsLocks::of(owner);
    let mut mem = match kind {
        VisitKind::Call => crate::vmofam::Session::call(),
        VisitKind::Local => crate::vmofam::Session::local(),
    };
    let r = f((&super::Index, &mut *held), &mut mem, &mut machine);
    // (the memory locks before the space's: the order they were taken in, reversed)
    drop(mem);
    drop(held);
    irq::restore(was);
    r
}

/// One part of `vmo_range_call` (and of a walk) under the object lock and the memory locks, no address space (B's visits are `visit_section`s); `f` gets
/// the call's context.
fn range_section<R>(
    must: bool, // (false for C: the frames taken must go back whatever became of the caller)
    f: impl FnOnce(&mut ksys::PCtx<'_, kmem::DirectMap, KernelMachine>) -> R,
) -> Result<R, Status> {
    locked_state(|s| -> Result<R, Status> {
        let me = if must {
            caller_pid(s)?
        } else {
            caller_pid(s).unwrap_or(0)
        };
        let mut machine = KernelMachine::default();
        // (no space: a walk's visits are sections of their own with no object lock, `visit_section`)
        let mut held = AsLocks::none();
        let mut mem = crate::vmofam::Session::call();
        let mut ctx = ksys::PCtx {
            objs: kcore::ipc::Kobjs::new(&mut s.reg, &mut s.sec),
            procs: &mut s.procs,
            spaces: &mut held,
            me,
            mem: &mut mem,
            machine: &mut machine,
        };
        Ok(f(&mut ctx))
    })
}

/// `vmo_decommit` and `vmo_set_size` (T207 PR 3a, 3d): the pages go a batch at a time, and each batch in three parts under different locks, with nothing
/// held between them: **A** the frames leave the VMO's index (memory locks only; from here a fault sees zeros), **B** each process that maps the span
/// has it cleared, one address space at a time, found by the VMO's list of mappings, **C** every hart drops its translations and the frames go back.
/// There is a switch point between batches. The VMO is busy from the first part to the last (`Vmos::range_end`, always run); a failure in the middle
/// leaves the batches before it done.
#[inline(never)] // (KT13: its batch of frames must not sit in the frame of a caller on every call's path)
fn vmo_range_call(n: usize, a: [u64; 6]) -> Reply {
    let call = match range_section(true, |ctx| ksys::vmo_range_begin(ctx, n, a)) {
        Ok(Ok(Some(c))) => c,
        Ok(Ok(None)) => return Ok((None, None)),
        Ok(Err(e)) | Err(e) => return bad(e),
    };
    let r = range_batches(n, call);
    // (T317: a pager's VMO kept its dirty pages: the clean ones went, and the call says BAD_STATE)
    let kept = range_finish_call(call, r.is_ok());
    match r {
        Ok(()) if kept => bad(Status::BadState),
        Ok(()) => Ok((None, None)),
        Err(e) => bad(e),
    }
}

/// The batches of `vmo_range_call`, with a switch point between two. A frame of its own (KT13): the batch is filled in place by each, one copy of its
/// frames, in this frame.
#[inline(never)]
fn range_batches(n: usize, call: ksys::RangeCall) -> Result<(), Status> {
    let mut batch = ksys::RangeBatch::EMPTY;
    loop {
        if range_batch(n, call, &mut batch)? {
            return Ok(());
        }
        // (the switch point: nothing is held; another hart takes the locks, and a thread that was woken runs)
        irq::window();
    }
}

/// One batch of `vmo_range_call`, its three parts A, B and C: whether the range is done. A frame of its own (KT13).
#[inline(never)]
fn range_batch(
    n: usize,
    call: ksys::RangeCall,
    batch: &mut ksys::RangeBatch,
) -> Result<bool, Status> {
    // A
    range_section(true, |ctx| ksys::vmo_range_take(ctx, call, batch))??;
    // B (a failure here stops the walk, not the batch: C still runs, or the frames taken would never go back)
    let walked = range_walk(n, call, batch);
    // C
    let done = range_section(false, |ctx| ksys::vmo_range_finish(ctx, n, call, batch))??;
    walked?;
    Ok(done)
}

/// Part B of `vmo_range_call`: each process that maps the batch's span has it cleared, one address space (and one node of the family) at a time, found
/// by the walk over the VMO's list of mappings (T335 A), in steps of the walker's budget with a preemption point at each `NotYet` (ASF1). A frame of
/// its own (KT13).
#[inline(never)]
fn range_walk(n: usize, call: ksys::RangeCall, batch: &mut ksys::RangeBatch) -> Result<(), Status> {
    loop {
        let visit = match range_section(true, |ctx| ksys::vmo_range_next_owner(ctx, call, batch))? {
            WalkStep::Visit(v) => v,
            // (the step's budget is spent, KW1: nothing is held; a preemption point, then the walk goes on from its cursor)
            WalkStep::NotYet => {
                irq::window();
                continue;
            }
            WalkStep::Done => return Ok(()),
        };
        // (a section of the owner's `AS` and the family's lock alone, no object lock: OSP5 item 3)
        visit_section(visit.owner, VisitKind::Call, |owners, mem, machine| {
            ksys::vmo_range_unmap_in(owners, mem, machine, (n, batch), visit)
        });
    }
}

/// The end of `vmo_range_call` (whether the call kept pages of a pager's VMO that were dirty): the VMO is no longer busy; for a shrink that ran to its end, the pages it took from a pager's VMO are not there to be
/// supplied, so the waits for them end (T317). A frame of its own (KT13).
#[inline(never)]
fn range_finish_call(call: ksys::RangeCall, ok: bool) -> bool {
    let kept = locked_state(|s| {
        let mut mem = crate::vmofam::Session::call();
        let f = mem.fam(call.id);
        let kept = f.vmos.range_end(f.mm, f.jobs, call.id, ok);
        if ok {
            ksys::pager::pager_shrunk(s, &mut mem, call.id);
        }
        kept
    });
    super::waits::wake_pager_waiters();
    kept
}

/// A walk over a VMO's mappings that a call's first section began (T335 C, `ksys::walks`: a SNAPSHOT's, a supply's, a writeback's), a space at a
/// time: the next space under the family's lock alone, then its visit holding that space's `AS` lock alone (and the shootdown of the harts that ran it
/// before the locks go), a switch point between two visits, never two spaces at once; then the walk's end (a supply's is the supply's own last
/// section). It runs to its end whatever became of the caller: the mark it took down would otherwise stay. A frame of its own (KT13).
#[inline(never)]
pub(super) fn walk_run(mut w: ksys::VmoWalk) {
    loop {
        let v = match range_section(false, |ctx| ksys::walks::walk_next_in(ctx, &mut w)) {
            Ok(WalkStep::Visit(v)) => v,
            // (the step's budget is spent, KW1: a preemption point with nothing held, then on from the cursor)
            Ok(WalkStep::NotYet) => {
                irq::window();
                continue;
            }
            Ok(WalkStep::Done) | Err(_) => break,
        };
        visit_section(v.owner, VisitKind::Call, |owners, mem, machine| {
            ksys::walks::walk_visit(owners, mem, machine, &w, v)
        });
        // (the switch point between two spaces: nothing is held)
        irq::window();
    }
    if matches!(
        w.end,
        ksys::WalkEnd::Snapshot { .. } | ksys::WalkEnd::Writeback
    ) {
        let _ = range_section(false, |ctx| ksys::walks::walk_end_in(ctx, &w));
        // (the threads the walk held off are woken, and their lends to this thread go)
        if let ksys::WalkEnd::Snapshot { source, child } = w.end {
            super::fence::ended(&[source, child]);
        } else {
            super::fence::ended(&[w.vmo()]);
        }
    }
}

/// The walk of a SNAPSHOT a call's section made (`(source, child)`, its fence up): begun in a section of its own, then `walk_run`. A frame of its own
/// (KT13).
#[inline(never)]
fn snapshot_run(sc: (u64, u64)) {
    let mut w = ksys::VmoWalk::EMPTY;
    let _ = range_section(false, |ctx| {
        ksys::walks::snapshot_walk_begin(ctx, sc, &mut w)
    });
    walk_run(w);
}

/// One section of the reclaim sweep (T321) under the locks it needs: the object lock, the memory locks, and the address space of process `own` if there is
/// one. The sweep has no caller (the idle loop runs it; a call that was refused memory runs it with nothing held), so none of its parts needs `me`.
#[inline(never)]
fn reclaim_section<R>(
    own: Option<u64>,
    f: impl FnOnce(&mut ksys::PCtx<'_, kmem::DirectMap, KernelMachine>) -> R,
) -> R {
    locked_state(|s| reclaim_in(s, own, f))
}

/// `reclaim_section` inside a hold of the object lock the caller has (the drop of a run is one hold: see `reclaim_drop`).
#[inline(never)]
fn reclaim_in<R>(
    s: &mut UserState,
    own: Option<u64>,
    f: impl FnOnce(&mut ksys::PCtx<'_, kmem::DirectMap, KernelMachine>) -> R,
) -> R {
    let mut machine = KernelMachine::default();
    let mut held = match own {
        Some(pid) => AsLocks::one(s, pid),
        None => AsLocks::none(),
    };
    let mut mem = crate::vmofam::Session::local();
    let mut ctx = ksys::PCtx {
        objs: kcore::ipc::Kobjs::new(&mut s.reg, &mut s.sec),
        procs: &mut s.procs,
        spaces: &mut held,
        me: 0,
        mem: &mut mem,
        machine: &mut machine,
    };
    f(&mut ctx)
}

/// One step of the reclaim sweep (T321, `ksys::reclaim`): pick a leaf of a pager's VMO, take the accessed flag from the mappings of the pages it ages and
/// names, and drop the run of victims that no mapping showed used. Each part is a section of its own with nothing held between them (K5). Returns the pages
/// dropped, `None` when no family is due. A frame of its own (KT13).
#[inline(never)]
fn reclaim_step(between: Between) -> Option<u64> {
    let mut step = match reclaim_section(None, ksys::reclaim::reclaim_pick) {
        ksys::reclaim::Picked::Nothing => return None,
        ksys::reclaim::Picked::Drained => return Some(0),
        ksys::reclaim::Picked::Step(st) => st,
    };
    loop {
        match reclaim_section(None, |c| ksys::reclaim::reclaim_age_next(c, &mut step)) {
            WalkStep::Visit(v) => {
                visit_section(v.owner, VisitKind::Local, |owners, mem, machine| {
                    ksys::reclaim::reclaim_age_in(owners, mem, machine, &mut step, v)
                });
            }
            // (the step's budget is spent, KW1: this pass's own point, nothing held)
            WalkStep::NotYet => between.point(),
            WalkStep::Done => break,
        }
    }
    if !reclaim_section(None, |c| ksys::reclaim::reclaim_settle(c, &step)) {
        return Some(0);
    }
    // (one hold of the object lock for the whole run, so that no switch point parks the thread with the VMO busy and its frames detached: a pager's
    // supply and a mapping of the VMO would answer RETRY until it ran again. The run is at most one batch of 64 pages, as a decommit's)
    Some(reclaim_drop(&step, between))
}

/// The drop of a step's run: the kernel's own decommit of a pager VMO's pages, as `vmo_range_call` runs it for the call (A the pages leave the index, B
/// every mapping goes and is shot down, C the frames go back, the pager VMO's job is credited), with no caller. Returns the pages dropped.
///
/// **One hold of the object lock per `ksys::reclaim::reclaim_drop_hold`**, which is the whole run for a walk that fits its budget and ends at a `NotYet` of
/// the walk or `DROP_HOLD_VISITS` visits (ASF1, KW1, OD290, OD291): this pass's own point (`between`) is passed there, and the next hold takes the walk up
/// from its cursor. The VMO stays busy across that point, as a `vmo_decommit`'s does across its windows. A frame of its own (KT13).
#[inline(never)]
fn reclaim_drop(step: &ksys::reclaim::Step, between: Between) -> u64 {
    let mut run = ksys::reclaim::DropRun::new();
    let mut batch = ksys::RangeBatch::EMPTY;
    while !locked_state(|s| {
        ksys::reclaim::reclaim_drop_hold(
            &mut HeldSections(s),
            step,
            &mut run,
            &mut batch,
            ksys::reclaim::DROP_HOLD_VISITS,
        )
    }) {
        between.point();
    }
    run.dropped
}

/// The kernel's sections of a drop (`ksys::reclaim::DropSections`): one hold of the object lock, in which each part is a `reclaim_in` section.
struct HeldSections<'a>(&'a mut UserState);

impl ksys::reclaim::DropSections<kmem::DirectMap, KernelMachine> for HeldSections<'_> {
    fn section<R>(
        &mut self,
        own: Option<u64>,
        f: impl FnOnce(&mut ksys::PCtx<'_, kmem::DirectMap, KernelMachine>) -> R,
    ) -> R {
        reclaim_in(self.0, own, f)
    }
}

/// What comes between two steps of a reclaim or swap-out pass (KW1).
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Between {
    /// Nothing: the idle loop's pass.
    Nothing,
    /// A switch point (`bkl::section`): a page fault's pass, which takes no interrupt on top of the fault's frame.
    Switch,
    /// A preemption point (`irq::window()`): a system call's pass.
    Window,
}

impl Between {
    /// The point between two steps.
    fn point(self) {
        match self {
            Between::Nothing => {}
            Between::Switch => crate::bkl::section(|| {}),
            Between::Window => irq::window(),
        }
    }
}

/// A pass's lock census path (MLK3): the passes a thread runs under memory pressure (`retry_after_reclaim`, a fault's retry, `swap_make_room`) are other VMOs' work,
/// counted as `reclaim_pass` and not on the call's path. The idle loop's passes keep `idle`. Returns the tag to put back.
fn enter_pass_path() -> u16 {
    // (no preemption point: the census adds none to what it measures)
    let was = crate::irq::save_and_disable();
    let now = crate::census::path_now();
    crate::irq::restore(was);
    if now == crate::census::path::IDLE {
        return now;
    }
    crate::census::enter_off(crate::census::path::RECLAIM_PASS)
}

/// One reclaim pass (T321, OD251): steps of the sweep until `want` pages were dropped, `max_steps` steps were taken, or no family is due. `between`: what
/// comes between two steps (a system call's pass has a preemption point, a page fault's a switch point, the idle loop's nothing). Returns the pages
/// dropped. Call with no lock held.
pub(crate) fn reclaim_pass(want: u64, max_steps: u64, between: Between) -> u64 {
    // (the passes take their own sections: a hart that holds the big lock here, a page fault's, would trip the lock's own assertion in the middle of a section; `bkl::released` releases it for them)
    assert!(
        !crate::bkl::holds(),
        "reclaim_pass entered with the big lock held"
    );
    let (mut dropped, mut steps) = (0u64, 0u64);
    kcore::reclaim::note_pass();
    let was = enter_pass_path();
    while dropped < want && steps < max_steps {
        steps = steps.saturating_add(1);
        match reclaim_step(between) {
            None => break,
            Some(n) => dropped = dropped.saturating_add(n),
        }
        if dropped < want && steps < max_steps {
            between.point();
        }
    }
    crate::census::set_path_off(was);
    dropped
}

/// One step of the swap-out sweep (T324, `ksys::swap`): pick a leaf of an anonymous VMO, take the accessed flag from the mappings of the pages it ages and
/// names, and write out the run of victims that no mapping showed used, a page at a time. Each part is a section of its own with nothing held between them
/// (K5). Returns the pages whose write was queued, `None` when no family is due. A frame of its own (KT13).
#[inline(never)]
fn swap_step(between: Between) -> Option<u64> {
    let mut step = match reclaim_section(None, ksys::swap::swap_pick) {
        ksys::reclaim::Picked::Nothing => return None,
        ksys::reclaim::Picked::Drained => return Some(0),
        ksys::reclaim::Picked::Step(st) => st,
    };
    loop {
        match reclaim_section(None, |c| ksys::reclaim::reclaim_age_next(c, &mut step)) {
            WalkStep::Visit(v) => {
                visit_section(v.owner, VisitKind::Local, |owners, mem, machine| {
                    ksys::reclaim::reclaim_age_in(owners, mem, machine, &mut step, v)
                });
            }
            // (the step's budget is spent, KW1: this pass's own point, nothing held)
            WalkStep::NotYet => between.point(),
            WalkStep::Done => break,
        }
    }
    let Some((first, end)) = reclaim_section(None, |c| ksys::swap::swap_settle(c, &step)) else {
        return Some(0);
    };
    let vmo = step.pick.vmo;
    let mut staged = 0u64;
    let mut page = first;
    while page < end {
        match swap_out_page(vmo, page, between) {
            kcore::swap::Stage::Staged { .. } => staged = staged.saturating_add(1),
            kcore::swap::Stage::GivenUp => {}
            // (no window page or no slot: the rest of the run waits for an answer)
            kcore::swap::Stage::Full => break,
        }
        page = page.saturating_add(1);
    }
    if staged > 0 {
        // (the requests go on the pagers' channels, and a pager found dead ends its waits)
        locked_state(|s| ksys::swap::swap_flush_all(s, &mut crate::vmofam::Session::local()));
        super::waits::wake_pager_waiters();
    }
    Some(staged)
}

/// The write-out of one page (T324): begin (the page is in transit, its frame pinned), take every mapping of it away one address space at a time with the
/// harts that ran it shot down (TLB2), and stage the write if nothing touched the page meanwhile. A frame of its own (KT13).
#[inline(never)]
fn swap_out_page(vmo: u64, page: u64, between: Between) -> kcore::swap::Stage {
    let Some((pfn, mut walk)) = reclaim_section(None, |c| ksys::swap::swap_out_begin(c, vmo, page))
    else {
        return kcore::swap::Stage::GivenUp;
    };
    loop {
        match reclaim_section(None, |c| ksys::swap::swap_unmap_next(c, vmo, &mut walk)) {
            WalkStep::Visit(v) => {
                visit_section(v.owner, VisitKind::Local, |owners, mem, machine| {
                    ksys::swap::swap_unmap_in(owners, mem, machine, v)
                })
            }
            // (the step's budget is spent, KW1: this pass's own point, nothing held; the page stays in transit, its frame pinned)
            WalkStep::NotYet => between.point(),
            WalkStep::Done => break,
        }
    }
    locked_state(|s| {
        let _as = AsLocks::none();
        ksys::swap::swap_out_stage(s, &mut crate::vmofam::Session::local(), vmo, page, pfn)
    })
}

/// One swap-out pass (T324, OD254): steps of the sweep until `want` pages were queued for writing, `max_steps` steps were taken, or no family is due.
/// `between`: as `reclaim_pass`'s. Returns the pages queued. Call with no lock held.
pub(crate) fn swap_pass(want: u64, max_steps: u64, between: Between) -> u64 {
    assert!(
        !crate::bkl::holds(),
        "swap_pass entered with the big lock held"
    );
    let (mut staged, mut steps) = (0u64, 0u64);
    let was = enter_pass_path();
    while staged < want && steps < max_steps {
        steps = steps.saturating_add(1);
        match swap_step(between) {
            None => break,
            Some(n) => staged = staged.saturating_add(n),
        }
        if staged < want && steps < max_steps {
            between.point();
        }
    }
    crate::census::set_path_off(was);
    staged
}

/// The most times a thread that found the machine out of frames makes room and tries again (each try is one write that completed, or one pass that queued
/// writes: a bound that is never reached by a machine whose swap pager answers).
pub(crate) const SWAP_RETRIES: u32 = 1 << 16;

/// A thread found the machine out of frames (T324, OD254) and the reclaim of clean pages gave it none: with swap attached, queue write-outs and wait for one to
/// complete. `want` is the frames it lacks, `in_call` whether the wait is that of a call (a call's wait ends on an interrupt). True when it is worth trying
/// again: a write completed, or one was queued and had completed by the time the wait began. False when nothing can come of it: no swap, no page to write,
/// nothing in flight, or the area died. Nothing is held.
pub(crate) fn swap_make_room(want: u64, in_call: bool) -> bool {
    assert!(
        !crate::bkl::holds(),
        "swap_make_room entered with the big lock held"
    );
    if !kcore::swap::on() || crate::bkl::section(super::lifecycle::killed_now).is_some() {
        return false;
    }
    // (a thread of a NONPAGED job is the swap service or what it waits on: the room it would wait for is made by the service's own answers, and it would wait for
    // itself)
    if any_state(|s| {
        caller_pid(s)
            .ok()
            .and_then(|pid| s.procs.get(&pid).map(|p| p.job))
            .is_some_and(|j| crate::kmem::jobs().jobs().is_nonpaged(j))
    }) {
        return false;
    }
    let staged = swap_pass(
        want.clamp(1, kcore::reclaim::PASS_MAX_PAGES),
        kcore::reclaim::PASS_MAX_STEPS,
        if in_call {
            Between::Window
        } else {
            Between::Switch
        },
    );
    let Some(area) = any_state(|s| ksys::swap::room_area(s)) else {
        return false;
    };
    let need = kcore::aspace::PagerNeed {
        pager: area,
        vmo: kcore::swap::ROOM_VMO,
        page: 0,
    };
    match super::waits::pager_wait(need, in_call) {
        Ok(()) => true,
        // (nothing was in flight: the pages queued were answered already, or none could be queued)
        Err(Status::NoMemory) => staged > 0,
        // (the area died, or the caller was killed or interrupted: no more waits)
        Err(_) => false,
    }
}

/// One section of a chunked `vmo_create` of a LARGE VMO (T318) under the locks it needs (the object lock and the memory locks): `must` is false for the
/// sections that give frames back or take a block of a VMO nobody can reach yet, which run whatever became of the caller.
#[inline(never)]
fn large_section<R>(
    must: bool,
    f: impl FnOnce(&mut ksys::PCtx<'_, kmem::DirectMap, KernelMachine>) -> R,
) -> Result<R, Status> {
    large_section_asking(must, f, |_| None)
}

/// `large_section`, asking the collector for a pass in the section that refused (SFU7): `refusal` says what status the section's result is, if it is a refusal
/// (`vmo_create`'s begin and block steps).
#[inline(never)]
fn large_section_asking<R>(
    must: bool,
    f: impl FnOnce(&mut ksys::PCtx<'_, kmem::DirectMap, KernelMachine>) -> R,
    refusal: impl FnOnce(&R) -> Option<Status>,
) -> Result<R, Status> {
    let mut wake = false;
    let r = locked_state(|s| -> Result<R, Status> {
        let me = if must {
            caller_pid(s)?
        } else {
            caller_pid(s).unwrap_or(0)
        };
        let _ht = super::htlocks::TableLocks::one(s, me); // (the finish makes the handle in the caller's table: `HT` before the memory locks)
        let mut machine = KernelMachine::default();
        let mut held = AsLocks::none();
        let mut mem = crate::vmofam::Session::call();
        let mut ctx = ksys::PCtx {
            objs: kcore::ipc::Kobjs::new(&mut s.reg, &mut s.sec),
            procs: &mut s.procs,
            spaces: &mut held,
            me,
            mem: &mut mem,
            machine: &mut machine,
        };
        let r = f(&mut ctx);
        if let Some(status) = refusal(&r) {
            wake = collector::refused_in_section(s, nr::VMO_CREATE, Some(status));
        }
        Ok(r)
    });
    if wake {
        collector::kick();
    }
    r
}

/// `vmo_create` with LARGE (T318, NT's `MEM_LARGE_PAGES`): the VMO is made and charged (its pages and its large pages, QUOTA when either limit is spent),
/// then each 2 MiB block is taken from the allocator, zeroed and entered in the VMO's index under its own sections, with a switch point between two blocks
/// (a 2 MiB zeroing is the unit of work the locks are held for, as `vmo_commit`'s chunk is), and the handle is made last. Nothing of the VMO is reachable
/// until then. A failure, or a caller that was killed meanwhile (seen at the next block), gives the VMO back with every frame and every charge.
#[inline(never)]
pub(super) fn vmo_create_large_call(a: [u64; 6]) -> Reply {
    let make = match large_section_asking(
        true,
        |ctx| ksys::vmo_create_large_begin(ctx, &a),
        |r| r.as_ref().err().copied(),
    ) {
        Ok(Ok(m)) => m,
        Ok(Err(e)) | Err(e) => return bad(e),
    };
    let give_back = |e: Status| -> Reply {
        let _ = large_section(false, |ctx| {
            ksys::vmo_create_large_abort(&mut *ctx.mem, make)
        });
        bad(e)
    };
    for block in 0..make.blocks {
        // (`must`: a caller that went stops the taking here, and the VMO is given back)
        match large_section_asking(
            true,
            |ctx| ksys::vmo_create_large_step(&mut *ctx.mem, make, block),
            |r| r.as_ref().err().copied(),
        ) {
            Ok(Ok(())) => {}
            Ok(Err(e)) | Err(e) => return give_back(e),
        }
        // (the switch point: nothing is held; another hart takes the locks, and a thread that was woken runs)
        irq::window();
    }
    match large_section_asking(
        true,
        |ctx| ksys::vmo_create_large_finish(ctx, make),
        |r| r.as_ref().err().map(|e| e.0),
    ) {
        Ok(r) => r,
        // (the caller went while the blocks were taken: the finish did not run, so the VMO is still here to give back)
        Err(e) => give_back(e),
    }
}

/// `process_map` and `process_clone_region` (T297, X4): a mapping of more than `ksys::TABLE_CHUNK_PAGES` pages has its page tables built (and charged) a
/// slice at a time, each under the target's address-space lock and the memory locks with the switch point between two slices; the mapping itself is then
/// made in one short section, and a failure of the call gives the slices back the same way. A sibling that maps into the range meanwhile adopts the tables
/// it needs (a table belongs to no region, and the charge is per table). Small mappings go straight to `process_table_call`.
#[inline(never)]
fn process_map_call(n: usize, a: [u64; 6]) -> Reply {
    if n == nr::PROCESS_MAP && a[5] & abi::map_flags::REPLACE != 0 {
        return process_replace_call(a);
    }
    for _ in 0..MAP_ATTEMPTS {
        match map_attempt(n, a) {
            Attempt::Done(r) => return r,
            Attempt::Small => return process_table_call(n, a),
            Attempt::Again => {}
        }
    }
    bad(Status::Retry)
}

/// One section of a replacement (T306) under the locks it needs: `resolve` (the begin and the end, whose handles name the target) resolves them first
/// and holds the space they name (`ksys::call_spaces`: the target's, T335), else (a step, the abort) the target the begin named; `f` gets the call's
/// context.
#[inline(never)]
fn replace_section<R>(
    resolve: Option<&[u64; 6]>,
    tpid: u64,
    f: impl FnOnce(&mut ksys::PCtx<'_, kmem::DirectMap, KernelMachine>) -> Result<R, Status>,
) -> Result<R, Status> {
    locked_state(|s| -> Result<R, Status> {
        // (a step and the abort act on the target the begin named and use no caller: they run to the end, or put the regions back, even for a
        // caller that is being killed meanwhile)
        let me = if resolve.is_some() {
            caller_pid(s)?
        } else {
            caller_pid(s).unwrap_or(0)
        };
        let mut held = match resolve {
            Some(a) => AsLocks::of_call(s, me, nr::PROCESS_MAP, a),
            None => AsLocks::one(s, tpid),
        };
        in_spaces(s, (me, &mut held), f)
    })
}

/// The rest of a section whose `AS` locks the caller took (`held`): the memory locks, then `f` on the call's context (a frame of its own: KT13, so that the
/// holds and the memory session do not share one).
#[inline(never)]
fn in_spaces<R>(
    s: &mut UserState,
    (me, held): (u64, &mut ksys::Spaces),
    f: impl FnOnce(&mut ksys::PCtx<'_, kmem::DirectMap, KernelMachine>) -> R,
) -> R {
    let mut machine = KernelMachine::default();
    let mut mem = crate::vmofam::Session::call();
    let mut ctx = ksys::PCtx {
        objs: kcore::ipc::Kobjs::new(&mut s.reg, &mut s.sec),
        procs: &mut s.procs,
        spaces: held,
        me,
        mem: &mut mem,
        machine: &mut machine,
    };
    f(&mut ctx)
}

/// `process_map` with REPLACE (T306, NT's `MEM_REPLACE_PLACEHOLDER`): a large mapping's page tables in slices first (as `process_map_call`), then the
/// regions in the range are marked replacing under the target's lock (every check is there; the handle resolved first, T335), their translations go a batch at a time under the
/// target's lock with a shootdown before it is let go and the switch point between batches (a sibling that touches the range meanwhile maps the old
/// page again, and the pass starts over), and the swap is one section: a sibling sees the old mapping or the new one, never a hole. A refusal anywhere
/// puts the old regions back as they were (all or nothing, KERNEL-V1-SPEC 3.5 as amended 2026-11-30).
#[inline(never)]
fn process_replace_call(a: [u64; 6]) -> Reply {
    // (the tables: a large mapping's in slices, each a section of its own; `map_plan` checks nothing that the begin does not check again)
    let planned = locked_state(|s| map_plan(s, nr::PROCESS_MAP, a));
    let mut plan = match planned {
        Ok(p) => p.map(|(p, _)| p),
        Err(e) => return bad(e),
    };
    if let Some(p) = plan.as_mut() {
        if let Err(e) = map_build(p) {
            map_undo(p);
            return bad(e);
        }
    }
    let r = replace_run(a);
    if r.is_err() {
        if let Some(p) = plan.as_mut() {
            map_undo(p);
        }
    }
    r.map(|()| (None, None)).map_err(|s| (s, None, None))
}

/// `process_replace_call` after its tables: the begin, the clearing steps and the end, or the abort. A frame of its own (KT13).
#[inline(never)]
fn replace_run(a: [u64; 6]) -> Result<(), Status> {
    let mut call = replace_section(Some(&a), 0, |ctx| ksys::process_replace_begin(ctx, a))?;
    let r = loop {
        match replace_section(None, call.tpid, |ctx| {
            ksys::process_replace_step(ctx, &mut call)
        }) {
            Ok(true) => {}
            Ok(false) => {
                irq::window(); // (the switch point between two batches)
                continue;
            }
            Err(e) => break Err(e),
        }
        match replace_section(Some(&a), call.tpid, |ctx| {
            Ok(ksys::process_replace_end(ctx, &a, &call))
        }) {
            Ok(Some(r)) => break r,
            Ok(None) => irq::window(), // (a page came back: clear again)
            Err(e) => break Err(e),
        }
    };
    if r.is_err() {
        // (the old regions as they were; a target that ended is its teardown's)
        let _ = replace_section(None, call.tpid, |ctx| {
            ksys::process_replace_abort(ctx, &call);
            Ok(())
        });
    }
    r
}

/// How one try of a mapping ended.
enum Attempt {
    /// The call's answer.
    Done(Reply),
    /// Not a mapping that needs slices: the ordinary call.
    Small,
    /// What was built went stale: it is given back, and the call starts again.
    Again,
}

/// One try of `process_map_call`: the plan, its slices (a section each), and the mapping.
#[inline(never)]
fn map_attempt(n: usize, a: [u64; 6]) -> Attempt {
    let planned = locked_state(|s| map_plan(s, n, a));
    let (mut plan, a2) = match planned {
        Ok(Some(p)) => p,
        Ok(None) => return Attempt::Small,
        Err(e) => return Attempt::Done(bad(e)),
    };
    if let Err(e) = map_build(&mut plan) {
        map_undo(&mut plan);
        return Attempt::Done(bad(e));
    }
    let mut walk = None;
    let made = locked_state(|s| map_final(s, (n, a2), &plan, &mut walk));
    // (a SNAPSHOT clone's write-protect of its source's mappings, a space at a time, before the call answers: COW1, T335 C)
    if let Some(sc) = walk {
        snapshot_run(sc);
    }
    map_finish(&mut plan, made)
}

/// Every slice of `plan`'s tables, each a section of its own with the switch point between. A frame of its own (KT13).
#[inline(never)]
fn map_build(plan: &mut ksys::TablePlan) -> Result<(), Status> {
    loop {
        if locked_state(|s| map_slice(s, plan, false))? {
            return Ok(());
        }
        irq::window();
    }
}

/// What the final section said, and the slices given back when the call failed or went stale. A frame of its own (KT13).
#[inline(never)]
fn map_finish(plan: &mut ksys::TablePlan, made: Option<Reply>) -> Attempt {
    match made {
        Some(Ok((first, second))) => Attempt::Done(Ok((plan.placed.or(first), second))),
        Some(Err(x)) if plan.placed.is_some() && x.0 == Status::InvalidArgs => {
            // (the place is taken by a sibling since: place again)
            map_undo(plan);
            Attempt::Again
        }
        Some(Err(x)) => {
            map_undo(plan);
            Attempt::Done(Err(x))
        }
        None => {
            map_undo(plan);
            Attempt::Again
        }
    }
}

/// How many times a large mapping is started again after what it built went stale (see `process_map_call`).
const MAP_ATTEMPTS: u32 = 8;

/// `process_map_call`'s first part: the plan, and the arguments the final call is made with (an ANYWHERE mapping names its place).
#[inline(never)]
fn map_plan(
    s: &mut UserState,
    n: usize,
    a: [u64; 6],
) -> Result<Option<(ksys::TablePlan, [u64; 6])>, Status> {
    let me = caller_pid(s)?;
    // (the handles resolved first: the target's space, or a clone's source and target, T335)
    let mut held = AsLocks::of_call(s, me, n, &a);
    in_spaces(s, (me, &mut held), |ctx| {
        let mut a2 = a;
        Ok(ksys::tables_prepare(ctx, n, &mut a2)?.map(|p| (p, a2)))
    })
}

/// One slice of the tables of `plan`, built (`undo` false: whether all are built) or given back (`undo` true: whether none is left built).
#[inline(never)]
fn map_slice(s: &mut UserState, plan: &mut ksys::TablePlan, undo: bool) -> Result<bool, Status> {
    let me = caller_pid(s).unwrap_or(0);
    let mut machine = KernelMachine::default();
    let mut held = AsLocks::one(s, plan.tpid);
    map_slice_in(s, (me, &mut held), &mut machine, (plan, undo))
}

/// `map_slice` over this machine's memory (the locks are the caller's; a frame of its own: KT13).
#[inline(never)]
fn map_slice_in(
    s: &mut UserState,
    (me, held): (u64, &mut ksys::Spaces),
    machine: &mut KernelMachine,
    (plan, undo): (&mut ksys::TablePlan, bool),
) -> Result<bool, Status> {
    let mut mem = crate::vmofam::Session::call();
    let mut ctx = ksys::PCtx {
        objs: kcore::ipc::Kobjs::new(&mut s.reg, &mut s.sec),
        procs: &mut s.procs,
        spaces: held,
        me,
        mem: &mut mem,
        machine,
    };
    if undo {
        Ok(ksys::tables_undo_step(&mut ctx, plan))
    } else {
        ksys::tables_step(&mut ctx, plan)
    }
}

/// Give back every slice of `plan` (each a section of its own, with the switch point between).
#[inline(never)]
fn map_undo(plan: &mut ksys::TablePlan) {
    while !locked_state(|s| map_slice(s, plan, true)).unwrap_or(true) {
        irq::window();
    }
}

/// The mapping itself, its tables built; `None` when they are no longer the ones it needs (`ksys::tables_current`).
#[inline(never)]
fn map_final(
    s: &mut UserState,
    (n, a): (usize, [u64; 6]),
    plan: &ksys::TablePlan,
    walk: &mut Option<(u64, u64)>,
) -> Option<Reply> {
    let me = match caller_pid(s) {
        Ok(me) => me,
        Err(e) => return Some(bad(e)),
    };
    let mut machine = KernelMachine::default();
    // (the handles resolved first: the target's space, or a clone's source and target, T335)
    let mut held = AsLocks::of_call(s, me, n, &a);
    map_final_in(s, (me, &mut held), &mut machine, (n, a, plan), walk)
}

/// `map_final` over this machine's memory (the locks are the caller's; a frame of its own: KT13).
#[inline(never)]
fn map_final_in(
    s: &mut UserState,
    (me, held): (u64, &mut ksys::Spaces),
    machine: &mut KernelMachine,
    (n, a, plan): (usize, [u64; 6], &ksys::TablePlan),
    walk: &mut Option<(u64, u64)>,
) -> Option<Reply> {
    // (room for a SNAPSHOT clone's walkers first, OD284)
    if let Err(e) = super::fence::reserve(&mut s.walkers, 2) {
        return Some(bad(e));
    }
    let mut mem = crate::vmofam::Session::call();
    let mut ctx = ksys::PCtx {
        objs: kcore::ipc::Kobjs::new(&mut s.reg, &mut s.sec),
        procs: &mut s.procs,
        spaces: held,
        me,
        mem: &mut mem,
        machine,
    };
    if !ksys::tables_current(&mut ctx, n, &a, plan) {
        return None;
    }
    let r = ksys::proc_call_prebuilt(n, a, &mut ctx).unwrap_or_else(|| bad(Status::BadSyscall));
    *walk = ctx.machine.take_snapshot();
    if let Some((source, child)) = *walk {
        super::fence::register(&mut s.walkers, &[source, child]);
    }
    Some(r)
}

/// `process_unmap` (T207 PR 3b): the regions are marked dying under the locks of the call (every failure is there), then the mappings go a batch at a
/// time, each batch under the target's address-space lock and the memory locks with a shootdown before they are let go, and the switch point between
/// two batches. A sibling that touches the range meanwhile takes an exception (a dying region is no region).
#[inline(never)] // (KT13: its batch of frames must not sit in the frame of a caller on every call's path)
fn process_unmap_call(a: [u64; 6]) -> Reply {
    // the first part: the handle resolved first, then the target's space alone (T335)
    let call = locked_state(|s| -> Result<ksys::UnmapCall, Status> {
        let me = caller_pid(s)?;
        let mut held = AsLocks::of_call(s, me, nr::PROCESS_UNMAP, &a);
        in_spaces(s, (me, &mut held), |ctx| ksys::process_unmap_begin(ctx, a))
    });
    let call = match call {
        Ok(c) => c,
        Err(e) => return bad(e),
    };
    let cursor = core::cell::Cell::new(call.start);
    let part = |end: bool| -> Result<bool, Status> {
        locked_state(|s| -> Result<bool, Status> {
            let me = caller_pid(s)?;
            let mut machine = KernelMachine::default();
            let mut held = AsLocks::one(s, call.tpid);
            let mut mem = crate::vmofam::Session::call();
            let mut ctx = ksys::PCtx {
                objs: kcore::ipc::Kobjs::new(&mut s.reg, &mut s.sec),
                procs: &mut s.procs,
                spaces: &mut held,
                me,
                mem: &mut mem,
                machine: &mut machine,
            };
            if end {
                // (the tables go a slice at a time too: `ksys::TABLE_CHUNK_PAGES` of address space, and the switch point between two slices)
                let mut at = cursor.get();
                let done = ksys::process_unmap_end_step(&mut ctx, call, &mut at);
                cursor.set(at);
                Ok(done)
            } else {
                ksys::process_unmap_step(&mut ctx, call)
            }
        })
    };
    let finish = || {
        while part(true) == Ok(false) {
            irq::window();
        }
    };
    let mut r = part(false);
    while r == Ok(false) {
        irq::window();
        r = part(false);
    }
    match r {
        Ok(_) => {
            finish();
            Ok((None, None))
        }
        Err(e) => {
            // (the end runs on every path: what the unmap did not finish is given back, and a target that is gone has nothing to give: T297)
            finish();
            bad(e)
        }
    }
}

/// `process_protect` (T207 PR 3b): the regions take their new permissions under the locks of the call (every failure is there), then the page-table
/// entries follow a batch at a time under the target's address-space lock, with the switch point between batches; the shootdown and the
/// instruction-cache sync come before the call returns (M9).
#[inline(never)] // (KT13: its batch of frames must not sit in the frame of a caller on every call's path)
fn process_protect_call(n: usize, a: [u64; 6]) -> Reply {
    // (the handle resolved first, then the target's space alone: T335)
    let call = locked_state(|s| -> Result<ksys::ProtectCall, Status> {
        let me = caller_pid(s)?;
        let mut held = AsLocks::of_call(s, me, nr::PROCESS_PROTECT, &a);
        in_spaces(s, (me, &mut held), |ctx| {
            ksys::process_protect_begin(ctx, a)
        })
    });
    let mut call = match call {
        Ok(c) => c,
        Err(e) => return bad(e),
    };
    let part = |call: &mut ksys::ProtectCall, end: bool| -> Result<bool, Status> {
        locked_state(|s| -> Result<bool, Status> {
            let me = caller_pid(s)?;
            let mut machine = KernelMachine::default();
            let mut held = AsLocks::one(s, call.tpid);
            let mut mem = crate::vmofam::Session::call();
            let mut ctx = ksys::PCtx {
                objs: kcore::ipc::Kobjs::new(&mut s.reg, &mut s.sec),
                procs: &mut s.procs,
                spaces: &mut held,
                me,
                mem: &mut mem,
                machine: &mut machine,
            };
            if end {
                ksys::process_protect_end(&mut ctx, n, *call);
                Ok(true)
            } else {
                ksys::process_protect_step(&mut ctx, n, call)
            }
        })
    };
    let mut r = part(&mut call, false);
    while r == Ok(false) {
        irq::window();
        r = part(&mut call, false);
    }
    match r {
        Ok(_) => {
            let _ = part(&mut call, true);
            Ok((None, None))
        }
        Err(e) => {
            // (what was changed before the refusal still reaches every instruction fetch: M9)
            let _ = part(&mut call, true);
            bad(e)
        }
    }
}

/// The calls that only read and change the process table (`ksys::proc_call`).
#[inline(never)] // (a frame of its own, not folded into `process_call`: KT13, T172)
pub(super) fn process_table_call(n: usize, a: [u64; 6]) -> Reply {
    if n == nr::OBJECT_GET_INFO
        && matches!(
            a[1],
            abi::info::THREAD | abi::info::PROCESS | abi::info::JOB
        )
    {
        thread::charge_running(); // (the CPU time of what runs now, the caller included, is brought up to date before it is read: AB6)
    }
    let mut walk = None;
    let r = locked_state(|s| process_table_locked(s, n, a, &mut walk));
    // (a SNAPSHOT's write-protect of its source's mappings, a space at a time, before the call answers: COW1)
    if let Some(sc) = walk {
        snapshot_run(sc);
    }
    r
}

/// `process_table_call` under the object lock: the CPU times it may report, the address spaces it needs, then the call.
#[inline(never)]
fn process_table_locked(
    s: &mut UserState,
    n: usize,
    a: [u64; 6],
    walk: &mut Option<(u64, u64)>,
) -> Reply {
    let me = caller_pid(s).map_err(|e| (e, None, None))?;
    let _ht = super::htlocks::TableLocks::of_call(s, me, n, &a); // (`HT` before `AS` and the memory locks; a clone's source and target)
    table_call_machine(s, me, n, a, walk)
}

/// The call with its machine (a frame of its own, KT13: the table locks of the caller are held by the frame above).
#[inline(never)]
fn table_call_machine(
    s: &mut UserState,
    me: u64,
    n: usize,
    a: [u64; 6],
    walk: &mut Option<(u64, u64)>,
) -> Reply {
    let mut machine = KernelMachine::default();
    if n == nr::OBJECT_SET_NAME {
        machine.current_tid = thread::current(); // (handle 0 names the calling thread, OF6)
    }
    if n == nr::OBJECT_GET_INFO {
        machine.read_cpu(s, me, a); // (before the memory lock: AB6)
        if machine.no_memory {
            return Err((Status::NoMemory, None, None));
        }
    }
    let r = table_call_in_spaces(s, me, &mut machine, n, a);
    *walk = machine.take_snapshot();
    match machine.label() {
        Some(label) if n == nr::OBJECT_SET_NAME && r.is_ok() => give_label(label),
        _ => r,
    }
}

/// The address spaces the call needs, then the call (a frame of its own, KT13: the space guards are dropped when it returns, before a thread's name is written).
#[inline(never)]
fn table_call_in_spaces(
    s: &mut UserState,
    me: u64,
    machine: &mut KernelMachine,
    n: usize,
    a: [u64; 6],
) -> Reply {
    // (the handles resolved first, then the spaces they name, before the memory locks: none, the caller's, the target's, or a clone's source and
    // target; a SNAPSHOT's write-protect of its source's other mappings is a walk after the section, which it leaves in `machine`: T335 C)
    let mut held = AsLocks::of_call(s, me, n, &a);
    snapshot_call_in(s, (me, &mut held), machine, (n, a))
}

/// `proc_call_in` for a call that may make a SNAPSHOT (`vmo_create_child`, `process_clone_region`): room for its walkers first (NO_MEMORY, nothing
/// changed), and the walker registered in the section that put the fence up (OD284: a thread the fence holds off lends to this one). A frame of its
/// own (KT13).
#[inline(never)]
fn snapshot_call_in(
    s: &mut UserState,
    (me, held): (u64, &mut ksys::Spaces),
    machine: &mut KernelMachine,
    (n, a): (usize, [u64; 6]),
) -> Reply {
    if n == nr::VMO_CREATE_CHILD || n == nr::PROCESS_CLONE_REGION {
        super::fence::reserve(&mut s.walkers, 2).map_err(|e| (e, None, None))?;
    }
    let r = proc_call_in(s, (me, held), machine, n, a);
    if let After::Snapshot(source, child) = machine.after {
        super::fence::register(&mut s.walkers, &[source, child]);
    }
    r
}

/// `object_set_name` of a thread, after the call (OF6): the name goes into the scheduler's record now that the memory locks are dropped. BAD_STATE if the scheduler has
/// forgotten the thread (nothing else changed). A frame of its own (KT13).
#[inline(never)]
fn give_label((tid, name): (kcore::sched::Tid, kcore::name::DisplayName)) -> Reply {
    if thread::set_user_name(tid, name) {
        Ok((None, None))
    } else {
        Err((Status::BadState, None, None))
    }
}

/// `ksys::proc_call` over this machine's memory (the locks are the caller's).
#[inline(never)]
fn proc_call_in(
    s: &mut UserState,
    (me, held): (u64, &mut ksys::Spaces),
    machine: &mut KernelMachine,
    n: usize,
    a: [u64; 6],
) -> Reply {
    let mut mem = crate::vmofam::Session::call();
    let mut ctx = ksys::PCtx {
        objs: kcore::ipc::Kobjs::new(&mut s.reg, &mut s.sec),
        procs: &mut s.procs,
        spaces: held,
        me,
        mem: &mut mem,
        machine,
    };
    match ksys::proc_call(n, a, &mut ctx) {
        Some(r) => r,
        None => bad(Status::BadSyscall),
    }
}

/// After a call or a fault, and before a thread blocks or ends: what the thread owes before it runs on. The copies it logged are synced by it (COW1,
/// T335 slice E, OD285: `copy_sync`); one look at its own record when it owes nothing.
pub(crate) fn cow_sync() {
    if kcore::aspace::DRAIN_PENDING.load(core::sync::atomic::Ordering::Acquire)
        || crate::percpu::owed(|_, o| o.drain_owed())
    {
        // (LA1: the pages of VMOs that other calls closed: deferred work of others, counted under its own path with the drain and the notices below)
        let was = crate::census::enter_off(crate::census::path::CALL_TAIL_DRAIN);
        drain_dying();
        crate::census::set_path_off(was);
    }
    // (ODV1: a device domain whose last handle went is the device worker's to finish: nothing of it is done here. The negative control does it again)
    #[cfg(feature = "fault-deferred-on-tail")]
    crate::iommu::device_unit_inline();
    // (T317) a pager whose VMO went dirty is told: a hint written to its channel, once, never queued
    if kcore::aspace::NOTICE_PENDING.load(core::sync::atomic::Ordering::Acquire) {
        let was = crate::census::enter_off(crate::census::path::CALL_TAIL_DRAIN);
        send_notices();
        crate::census::set_path_off(was);
    }
    if !crate::percpu::owed(|_, o| o.is_pending()) {
        return;
    }
    copy_sync();
}

/// Write the dirty notices that are owed (T317, `ksys::pager::pager_send_notices`). A frame of its own (KT13).
#[inline(never)]
fn send_notices() {
    any_state(|s| {
        let mut mem = crate::vmofam::Session::call();
        ksys::pager::pager_send_notices(s, &mut mem);
    });
}

/// Give back the pages of the VMOs whose last reference went (T207 PR 3c), a batch at a time under the memory locks, with the switch point between
/// batches; nothing is held at it. Run by `cow_sync` at the tail of a full call or fault while `DRAIN_PENDING` is up or the thread owes a drain, by a
/// hot call's tail only when the thread owes one (`cowsync::Owed::owe_drain`, set by a section of its that left a VMO dying: HOT1), and by teardown;
/// so no thread is back in user mode with a VMO it left dying still draining.
///
/// The calling thread's wait is taken here: it is met when this returns with nothing dying anywhere. A caller holding the BKL takes one step and
/// leaves the rest; the wait goes back to it only if it was its own (a bystander that drains for others there, a stopped thread's park or the
/// collector, is given no duty, so its next hot call stays quiet), and the rest is drained by the next full-path `cow_sync`, which `DRAIN_PENDING`
/// still sends there.
pub(crate) fn drain_dying() {
    let mine = crate::percpu::owed(|_, o| o.take_drain());
    loop {
        let was = irq::save_and_disable();
        let more = crate::vmofam::drain_step(kcore::aspace::RANGE_STEP);
        irq::restore(was);
        if !more {
            return;
        }
        // (the switch point takes the BKL: a caller that already holds it leaves the rest for the next full call, which finds DRAIN_PENDING still
        // set, and gets its wait back only if it had one)
        if crate::bkl::holds() {
            crate::percpu::owed(|_, o| o.put_back_drain(mine));
            return;
        }
        irq::window();
    }
}

/// The running thread's copy sync (T335 section 3 (5), slice E, OD285): its own space's translations a copy-on-write fault replaced are dropped on every
/// hart that ran the space (MM8), then, for each family it logged into (`kcore::cowsync::Owed`), each entry **it** logged is taken under the family's
/// lock alone and walked over the node's mappings and every node's below it (`MapperWalk`, node-major, the bound read in the hold that took the entry),
/// one space at a time: the owner's `AS` alone, then the family's, its translations of that node cleared and its harts shot down before the locks go
/// (TLB2), with a point between sections (`copy_sync_point`: a preemption point, or with the big lock held the lock's release and a switch point). No other thread takes these entries, so when this returns nothing the thread logged is shown stale anywhere, and it may run on. Never more
/// than one `AS` at a time; none is held by the caller. A frame of its own (KT13).
#[inline(never)]
fn copy_sync() {
    let me = thread::current();
    if crate::percpu::owed(|_, o| o.take_own()) {
        // (the caller's own space with no object lock, OSP5 item 3: its process and cell found with no lock, its `AS` alone, interrupts off as before)
        if let Some(pid) = super::own_pid() {
            let was = irq::save_and_disable();
            let mut own = AsLocks::of(pid);
            // (the harts and ASIDs that ran the space, read now that the entries are gone, and the pages that went: OD158 (1), T312)
            if own.holds(pid) {
                let (cell, space) = own.parts(pid);
                if space.take_replaced() > 0 {
                    let batch = space.take_batch();
                    crate::smp::flush_space(cell, &batch, true);
                }
            }
            drop(own);
            irq::restore(was);
        }
    }
    while let Some(fam) = crate::percpu::owed(|_, o| o.next_family()) {
        // (where the look at the family's copy log has got to: kept across the thread's entries, so the family's log is looked at once, `COPY_SCAN_BUDGET`
        // entries a section)
        let mut cursor = usize::MAX;
        loop {
            let mut w = ksys::VmoWalk::EMPTY;
            match copy_section(|ctx| ksys::walks::copy_next_in(ctx, (fam, me), &mut cursor, &mut w))
            {
                ksys::walks::CopyNext::Begun => {}
                // (the look's budget is spent, KW1: the same point as between two sections of a walk)
                ksys::walks::CopyNext::More => {
                    copy_sync_point();
                    continue;
                }
                ksys::walks::CopyNext::None => break,
            }
            loop {
                match copy_section(|ctx| ksys::walks::walk_next_in(ctx, &mut w)) {
                    WalkStep::Visit(v) => {
                        visit_section(v.owner, VisitKind::Local, |owners, mem, machine| {
                            ksys::walks::walk_visit(owners, mem, machine, &w, v)
                        });
                    }
                    // (the step's budget is spent, KW1: the same point as between two spaces)
                    WalkStep::NotYet => {}
                    WalkStep::Done => break,
                }
                // (the point between two sections, with nothing held)
                copy_sync_point();
            }
            // (the walk's end: its family no longer holds takeovers off for it, OD285 (10))
            copy_section(|ctx| ksys::walks::walk_end_in(ctx, &w));
        }
    }
}

/// The stranger look (`kcore::aspace::Vmos::strangers_check`) a killed thread's call kept in the family of VMO `vmo` is not going to be asked for again:
/// it goes (ASF1, OD292). A frame of its own (KT13).
#[inline(never)]
pub(super) fn look_abandon(vmo: u64, look: u64) {
    any_state(|_| {
        let mut mem = crate::vmofam::Session::local();
        mem.fam(vmo).vmos.strangers_abandon(look);
    });
}

/// The point between two sections of the copy sync (KW1, ASF1, OD290): in a call's tail a preemption point (`irq::window`); in a **page fault's tail, and
/// wherever the caller holds the big lock** (X7 keeps a window off those), the big lock is let go and a switch point is passed as the reclaim pass's
/// `Between::Switch` is (`bkl::released`, then `bkl::section`'s own `preempt_point`), then taken again: nothing else is held, and the callers that hold
/// the lock across a look at their own state do their sync first (`wait_deadline_registered`). So no stretch of the sync under the big lock is longer
/// than one section, whatever the number of spaces that map what the thread copied.
#[inline(never)]
fn copy_sync_point() {
    if crate::bkl::holds() {
        // (the big lock is in the held stack itself: the check is made once it is let go)
        crate::bkl::released(|| {
            debug_assert!(
                crate::percpu::this().held.with(|h| h.is_empty()),
                "a copy sync's point with a lock held"
            );
            crate::bkl::section(|| {})
        });
    } else {
        irq::window();
    }
}

/// One section of the copy sync that holds no address space (a walk's begin, next and end): the object lock (taken, or the caller's) and the memory locks.
/// Its visits are `visit_section`s.
#[inline(never)]
fn copy_section<R>(f: impl FnOnce(&mut ksys::PCtx<'_, kmem::DirectMap, KernelMachine>) -> R) -> R {
    any_state(|s| {
        let me = caller_pid(s).unwrap_or(0);
        let mut machine = KernelMachine::default();
        // (no space: the visits are sections of their own with no object lock, `visit_section`)
        let mut held = AsLocks::none();
        let mut mem = crate::vmofam::Session::local();
        let mut ctx = ksys::PCtx {
            objs: kcore::ipc::Kobjs::new(&mut s.reg, &mut s.sec),
            procs: &mut s.procs,
            spaces: &mut held,
            me,
            mem: &mut mem,
            machine: &mut machine,
        };
        f(&mut ctx)
    })
}

/// The calling thread's process, with no lock (OSP5 item 3, `super::own_pid`): the hart's publication when it answers, the thread's own record
/// otherwise; never the thread table. The state the caller holds is not read.
pub(super) fn caller_pid(s: &UserState) -> Result<u64, Status> {
    // (the hart's `cur_pid` with no lock; after a sleep the state already held answers, so the scheduler's thread table is not taken under `OBJ0`)
    super::current_pid()
        .or_else(|| s.pid_of(thread::current()))
        .ok_or(Status::BadState)
}

#[inline(never)] // (a frame of its own, not folded into `process_call`: KT13, T172)
pub(super) fn process_create(a: [u64; 6]) -> Reply {
    // (SFU7: a refusal asks the collector for a pass in this very section and wakes it after; it waits for nothing)
    let mut wake = false;
    let r = locked_state(|s| -> Reply {
        let r = process_create_in(s, a);
        wake = collector::refused_in_section(s, nr::PROCESS_CREATE, status_of(&r));
        r
    });
    if wake {
        collector::kick();
    }
    r
}

/// `process_create` under the object lock.
#[inline(never)]
fn process_create_in(s: &mut UserState, a: [u64; 6]) -> Reply {
    {
        let me = caller_pid(s).map_err(|e| (e, None, None))?;
        let _ht = super::htlocks::TableLocks::one(s, me); // (the creator's table takes the process's first handle; `HT` before `AS` and the memory locks)
        let handle = create_steps(s, me, a).map_err(|e| (e, None, None))?;
        Ok((Some(handle), None))
    }
}

/// `process_create`'s three steps, under the creator's table lock (a frame of its own: KT13). Charge-then-publish (OSP4 part 2): the payer's
/// handle and the new process's object are taken holding no memory lock, an object lock coming before the ledger's gate and `FRAME`; the ledger is taken
/// around each charge alone, and the memory locks for the page table and the record alone.
#[inline(never)]
fn create_steps(s: &mut UserState, me: u64, a: [u64; 6]) -> Result<u64, Status> {
    let kernel_half_ok = kmem::kernel_half_unchanged(); // (before the memory locks: it takes them itself)
    let payer = create_charge(s, kernel_half_ok, me, a)?;
    let built = match create_build(s, payer) {
        Ok(b) => b,
        Err(e) => {
            // (JBO1: the process's count in its job, after the memory locks)
            ksys::process_create_unbuilt(s, kmem::job_heads(), payer);
            return Err(e);
        }
    };
    create_publish(s, me, built)
}

/// `process_create`'s charge: the payer's handle looked up holding no memory lock, the ledger's gate around each charge alone (a frame of its own: KT13).
#[inline(never)]
fn create_charge(
    s: &mut UserState,
    kernel_half_ok: bool,
    me: u64,
    a: [u64; 6],
) -> Result<kcore::job::Payer, Status> {
    ksys::process_create_charge(s, &mut kmem::lazy_jobs(), kernel_half_ok, me, a)
}

/// `process_create`'s publish: the objects taken holding no memory lock; a refusal drops the page table in a section of its own, after them
/// (a frame of its own: KT13).
#[inline(never)]
fn create_publish(s: &mut UserState, me: u64, built: ksys::CreateBuilt) -> Result<u64, Status> {
    ksys::process_create_publish(
        s,
        &mut kmem::lazy_jobs(),
        &mut |t| {
            let mut mem = crate::vmofam::Session::call();
            kcore::pagetable::PageTable::destroy_user(t, kcore::vmofam::MemAccess::mm(&mut mem));
        },
        me,
        built,
    )
}

/// `process_create`'s build under the memory locks (held in this frame alone: KT13), taking no object.
#[inline(never)]
fn create_build(s: &mut UserState, payer: kcore::job::Payer) -> Result<ksys::CreateBuilt, Status> {
    let mut mem = crate::vmofam::Session::call();
    let (jobs, mm) = mem.jobs_mm();
    ksys::process_create_build(
        s,
        mm,
        jobs,
        &kmem::kernel_table(),
        payer,
        random_stack_hint(),
    )
}

#[inline(never)] // (a frame of its own, not folded into `process_call`: KT13, T172)
pub(super) fn process_start(a: [u64; 6]) -> Reply {
    let pin = thread::take_spawn_pin(); // (T226: the test-only pin is consumed by this call, whatever its outcome)
    if !thread::user_thread_ids_left() {
        return bad(Status::NoMemory);
    }
    // The kernel stack is made first (NO_MEMORY with nothing changed), the thread is spawned in the same critical section that makes its start
    // and registers it (its first act is to take the object lock, so it cannot run before that is done: L20), and a refusal frees the stack.
    locked_state(|s| process_start_locked(s, a, pin))?;
    Ok((None, None))
}

/// `process_start` under the object lock: the stack, the start, the spawn.
#[inline(never)]
fn process_start_locked(
    s: &mut UserState,
    a: [u64; 6],
    pin: Option<usize>,
) -> Result<(), ReplyErr> {
    let me = caller_pid(s).map_err(|e| (e, None, None))?;
    process_start_steps(s, me, a, pin).map_err(|e| (e, None, None))
}

/// `process_start_locked` once the caller is known.
#[inline(never)]
fn process_start_steps(
    s: &mut UserState,
    me: u64,
    a: [u64; 6],
    pin: Option<usize>,
) -> Result<(), Status> {
    // (the kernel stack first: NO_MEMORY with nothing changed, before any other error, as it was; then the handle and the record, copied in from
    // the caller's memory holding the caller's space alone; then the target's alone: T335)
    let _ht = super::htlocks::TableLocks::of_call(s, me, nr::PROCESS_START, &a); // (the caller's and the target's: the bootstrap handle moves between them)
    let prepared = thread::prepare_user_thread().ok_or(Status::NoMemory)?;
    let rec = start_record_in(s, me, a)?;
    let mut held = AsLocks::one(s, rec.target());
    start_and_spawn(s, (me, &mut held), &rec, prepared, pin)
}

/// `ksys::process_start_record` under the caller's address-space lock and the memory locks (both let go on return: a frame of its own, KT13).
#[inline(never)]
fn start_record_in(s: &mut UserState, me: u64, a: [u64; 6]) -> Result<ksys::StartRecord, Status> {
    let mut own = AsLocks::one(s, me);
    let mut mem = crate::vmofam::Session::call();
    ksys::process_start_record(s, &mut own, &mut mem, me, a)
}

/// The start (`start_in`), then the spawn of its thread (a frame of its own: the call's `Spawn` lives here, KT13).
#[inline(never)]
fn start_and_spawn(
    s: &mut UserState,
    (me, held): (u64, &mut ksys::Spaces),
    rec: &ksys::StartRecord,
    prepared: thread::PreparedThread,
    pin: Option<usize>,
) -> Result<(), Status> {
    // (the memory locks are let go before the spawn: a kernel stack comes from the frames, and the object lock comes before them)
    let mut started = start_in(s, (me, held), rec)?;
    // (TTB3: no address-space lock is held across the registration, which takes the thread table's shard and the thread's own lock, both after it in the
    // order: the start has let go of the target's already, and this makes it so whatever the start did)
    held.release();
    spawn_registered(s, prepared, &mut started, pin);
    Ok(())
}

/// `ksys::process_start` with the system library mapped from this machine's memory (the memory locks are held only in this frame).
#[inline(never)]
fn start_in(
    s: &mut UserState,
    (me, held): (u64, &mut ksys::Spaces),
    rec: &ksys::StartRecord,
) -> Result<ksys::Spawn, Status> {
    let mut mem = crate::vmofam::Session::call();
    super::syslib::ensure(&mut mem);
    // (a library built just now leaves its family's section open: it ends before the start takes objects and the target's space, which come before
    // the memory locks, OSP4 part 2)
    mem.end();
    ksys::process_start(s, held, &mut mem, &mut super::syslib::KernelLib, me, rec)
}

#[inline(never)] // (a frame of its own, not folded into `process_call`: KT13, T172)
pub(super) fn process_kill(a: [u64; 6]) -> Reply {
    let ph = Handle(a[0]);
    let code = a[1] as i32;
    let (tpid, me) = locked_state(|s| -> Result<(u64, u64), ReplyErr> {
        let me = caller_pid(s).map_err(|e| (e, None, None))?;
        let tpid = ksys::kill_target(&s.reg, &s.procs, me, ph).map_err(|e| (e, None, None))?;
        Ok((tpid, me))
    })?;
    if tpid == me {
        exit_process(code);
    }
    // (a kill cannot be refused and allocates nothing, T257: a started process's threads are woken sixteen at a time, an unstarted one's teardown
    // has its sweep's room from `process_create`)
    request_kill(tpid, code);
    Ok((None, None))
}

/// `process_suspend(process)` and `process_resume(process)` (SIG2): stop or continue every thread of a process. Both need
/// SUSPEND on the handle (AC2: it was KILL), are idempotent, and refuse an ended process
/// (BAD_STATE). A process may stop itself: its calling thread parks as it returns.
#[inline(never)] // (a frame of its own, not folded into `process_call`: KT13, T172)
pub(super) fn process_stop(a: [u64; 6], stop: bool) -> Reply {
    let ph = Handle(a[0]);
    let tpid = locked_state(|s| -> Result<u64, ReplyErr> {
        let me = caller_pid(s).map_err(|e| (e, None, None))?;
        let tpid = ksys::stop_target(
            &mut kcore::ipc::Kobjs::new(&mut s.reg, &mut s.sec),
            &mut s.procs,
            me,
            ph,
            stop,
        )
        .map_err(|e| (e, None, None))?;
        // (KSC2: the process's word moves after the mark, which `stop_target` made; a stop kicks the harts that run a thread of it, a resume none)
        if let Some(p) = s.procs.get(&tpid) {
            if stop {
                // a thread running user code on another hart parks at its next trap: the flag is set first and the kick comes
                // in the same locked region (as for a kill)
                crate::smp::raise_attention(p.aspace.attention(), tpid, true, || ());
            } else {
                p.aspace.attention().bump();
            }
        }
        Ok(tpid)
    })?;
    if !stop {
        wake_threads_of(tpid);
    }
    Ok((None, None))
}

/// Spawn the kernel thread a call made a start for, on the stack prepared for it, and register it (EX1): known to `thread_suspend` and the rest from
/// the moment the call returns, a SUSPENDED one stopped, with its register image, before the handle that can resume it is handed back. Cannot fail.
#[inline(never)]
fn spawn_registered(
    s: &mut UserState,
    prepared: thread::PreparedThread,
    spawn: &mut ksys::Spawn,
    pin: Option<usize>,
) -> Tid {
    let clock = s.procs.get(&spawn.pid).map_or(0, |p| p.clock);
    // (TTB3: the user part goes into the record at the insert, complete: the record is in the table with it before the thread can run, P6)
    let part = spawn.take_part();
    let tid = thread::spawn_prepared(
        prepared,
        "user",
        spawn.prio,
        user_thread_main,
        spawn.token,
        pin,
        (clock, part),
    );
    s.clocks.thread_started(clock); // (OF2: how many threads can run the process's clock at once, for its alarm's arming)
    ksys::thread_registered_by_spawner(s, tid, spawn);
    tid
}

/// `thread_spawn(process, args) -> handle, tid` (SYSCALLS.md, SCHED-SMP-SPEC 5.3): create and start a thread (`ksys::thread_spawn`), then spawn it.
#[inline(never)] // (a frame of its own, not folded into `process_call`: KT13, T172)
pub(super) fn thread_spawn(a: [u64; 6]) -> Reply {
    let pin = thread::take_spawn_pin(); // (T226: the test-only pin is consumed by this call, whatever its outcome)
                                        // One critical section (KT9): the kernel stack first (NO_MEMORY with nothing changed), the call, the spawn and the spawner's half of the registration.
                                        // The new thread's first act is to take the object lock, so it cannot run a line of `user_thread_main` (or exit) before that half is done (L20).
                                        // (SFU7: a refusal, the ids check included, asks the collector for a pass in this very section and wakes it after; it waits for nothing. A pass can free a
                                        // process only a cycle held, and its threads' ids come back)
    let mut wake = false;
    let r = locked_state(|s| {
        let r = if thread::user_thread_ids_left() {
            thread_spawn_locked(s, a, pin)
        } else {
            Err((Status::NoMemory, None, None))
        };
        let status = r.as_ref().err().map(|e| e.0);
        wake = collector::refused_in_section(s, nr::THREAD_SPAWN, status);
        r
    });
    if wake {
        collector::kick();
    }
    let (handle, tid) = r?;
    Ok((Some(handle), Some(tid)))
}

/// `thread_spawn` under the object lock.
#[inline(never)]
fn thread_spawn_locked(
    s: &mut UserState,
    a: [u64; 6],
    pin: Option<usize>,
) -> Result<(u64, Tid), ReplyErr> {
    let me = caller_pid(s).map_err(|e| (e, None, None))?;
    thread_spawn_steps(s, me, a, pin).map_err(|e| (e, None, None))
}

/// `thread_spawn_locked` once the caller is known.
#[inline(never)]
fn thread_spawn_steps(
    s: &mut UserState,
    me: u64,
    a: [u64; 6],
    pin: Option<usize>,
) -> Result<(u64, Tid), Status> {
    let creator = creator_prio(s);
    let _ht = super::htlocks::TableLocks::one(s, me); // (the thread's handle goes into the caller's table; `HT` before `AS`)
                                                      // (the kernel stack first: NO_MEMORY with nothing changed, before any other error, as it was; then the record, copied in from the caller's memory
                                                      // holding the caller's space alone; then the handle resolved and the target's space alone: T335)
    let prepared = thread::prepare_user_thread().ok_or(Status::NoMemory)?;
    let rec = spawn_record_in(s, me, a)?;
    let mut held = match ksys::spawn_target(&s.reg, &s.procs, me, a[0]) {
        Some(t) => AsLocks::one(s, t),
        // (the call refuses the handle with the same lookup, before it reaches a space)
        None => AsLocks::none(),
    };
    spawn_and_register(s, (me, creator, a), (&mut held, &rec), prepared, pin)
}

/// `ksys::thread_spawn_record` under the caller's address-space lock and the memory locks (both let go on return: a frame of its own, KT13).
#[inline(never)]
fn spawn_record_in(s: &mut UserState, me: u64, a: [u64; 6]) -> Result<ksys::SpawnRecord, Status> {
    let mut own = AsLocks::one(s, me);
    let mut mem = crate::vmofam::Session::call();
    ksys::thread_spawn_record(s, &mut own, &mut mem, me, a)
}

/// `thread_spawn_steps` once the kernel stack is prepared: the call, then the spawn and its registration (the `Spawn` lives in this frame only:
/// KT13).
#[inline(never)]
fn spawn_and_register(
    s: &mut UserState,
    (me, creator, a): (u64, kcore::sched::Prio, [u64; 6]),
    (held, rec): (&mut ksys::Spaces, &ksys::SpawnRecord),
    prepared: thread::PreparedThread,
    pin: Option<usize>,
) -> Result<(u64, Tid), Status> {
    let mut spawn = spawn_in(s, (me, held), creator, a, rec)?;
    let handle = spawn.handle;
    // (TTB3: no address-space lock is held across the registration, which takes the thread table's shard and the thread's own lock, both after it in the order)
    held.release();
    Ok((handle, spawn_registered(s, prepared, &mut spawn, pin)))
}

/// `ksys::thread_spawn` over this machine's memory (the memory locks are held only in this frame).
#[inline(never)]
fn spawn_in(
    s: &mut UserState,
    (me, held): (u64, &mut ksys::Spaces),
    creator: kcore::sched::Prio,
    a: [u64; 6],
    rec: &ksys::SpawnRecord,
) -> Result<ksys::Spawn, Status> {
    let mut mem = crate::vmofam::Session::call();
    ksys::thread_spawn(s, held, &mut mem, (me, creator), a, rec)
}

/// `thread_interrupt(thread)` (T56, SCHED-SMP-SPEC task 26): set the thread's interrupt flag and wake it. The next blocking
/// wait that would sleep (object_wait, port_wait, futex_wait, channel_call, with a deadline other than 0) returns
/// INTERRUPTED and takes the flag; one that is satisfied, or a poll, leaves it. It ends waits, not running code.
/// Needs MANAGE on a thread handle; a thread that has ended is BAD_STATE.
#[inline(never)] // (a frame of its own, not folded into `process_call`: KT13, T172)
pub(super) fn thread_interrupt(a: [u64; 6]) -> Reply {
    // (the full path of a call the quiet path declined: `hot::thread_interrupt_hot` is the call with no object lock)
    let tid = locked_state(|s| -> Result<Tid, ReplyErr> {
        let me = caller_pid(s).map_err(|e| (e, None, None))?;
        let (tid, _) = thread_target(s, me, a[0], Rights::MANAGE)?;
        s.set_interrupt(tid, true);
        Ok(tid)
    })?;
    // (after the state closure has ended: a wake can switch threads; the flag is stored first, PK1)
    super::wake::wake_id(tid);
    Ok((None, None))
}

/// The job of user thread `tid`, from the state the caller holds (`fp::write_fp` charges the register state to it and must not open the state again).
fn job_of(s: &UserState, tid: kcore::sched::Tid) -> Option<kcore::job::JobId> {
    let pid = s.pid_of(tid)?;
    Some(s.procs.get(&pid)?.job)
}

/// `pager_create() -> (pager, channel)` (MM9).
#[inline(never)] // (a frame of its own, not folded into `process_call`: KT13, T172)
pub(super) fn pager_create_call(a: [u64; 6]) -> Reply {
    locked_state(|s| -> Reply {
        let me = caller_pid(s).map_err(|e| (e, None, None))?;
        let _ht = super::htlocks::TableLocks::one(s, me); // (before the ledger's gate)
        let (p, c) = ksys::pager::pager_create(s, &mut kmem::lazy_jobs(), me, a)
            .map_err(|e| (e, None, None))?;
        Ok((Some(p), Some(c)))
    })
}

/// `pager_supply(pager, vmo, offset, length, source, source_offset)` (MM9). A partly done supply still ends the waits of the pages it moved.
///
/// Three parts (T335 C, `ksys::walks`): the first section checks everything and marks the source (from here a fault on it waits, and a call that would
/// change it waits for the supply, lending, and is made again: OD284); the walk takes the source's pages out of every space that maps them, a space at a time with a switch point between; the
/// last section moves the frames and takes the mark down, whatever became of the caller meanwhile.
#[inline(never)] // (a frame of its own, not folded into `process_call`: KT13, T172)
pub(super) fn pager_supply_call(a: [u64; 6]) -> Reply {
    let mut call = ksys::pager::SupplyCall::EMPTY;
    let r = match locked_state(|s| pager_supply_first(s, a, &mut call)) {
        Ok(()) => {
            walk_run(call.walk);
            let r = match locked_state(|s| {
                ksys::pager::pager_supply_finish(s, &mut crate::vmofam::Session::call(), &call)
            }) {
                Ok(()) => Ok((None, None)),
                Err(e) => bad(e),
            };
            // (the source's mark is down: the threads it held off are woken, and their lends to this thread go)
            super::fence::ended(&[call.source()]);
            r
        }
        Err(e) => bad(e),
    };
    super::waits::wake_pager_waiters();
    r
}

/// `pager_supply`'s first section, under the object lock and the memory locks (no address space: a frame of its own, KT13).
#[inline(never)]
fn pager_supply_first(
    s: &mut UserState,
    a: [u64; 6],
    call: &mut ksys::pager::SupplyCall,
) -> Result<(), Status> {
    let me = caller_pid(s)?;
    // (room for the source's walker first: a thread its fence holds off lends to this one, OD284)
    super::fence::reserve(&mut s.walkers, 1)?;
    ksys::pager::pager_supply_begin(s, &mut crate::vmofam::Session::call(), me, a, call)?;
    super::fence::register(&mut s.walkers, &[call.source()]);
    Ok(())
}

/// `pager_query_dirty(pager, vmo, offset, length, buffer, entries) -> (actual, avail)` (T317).
#[inline(never)] // (a frame of its own, not folded into `process_call`: KT13, T172)
pub(super) fn pager_query_dirty_call(a: [u64; 6]) -> Reply {
    locked_state(|s| -> Reply {
        let me = caller_pid(s).map_err(|e| (e, None, None))?;
        // (the caller's own space: the buffer is written, and a copy that faults is the caller's)
        let mut own = AsLocks::one(s, me);
        if !own.holds(me) {
            return Err((Status::BadState, None, None));
        }
        let (actual, avail) = query_dirty_in(s, (me, &mut *own), a).map_err(|e| (e, None, None))?;
        Ok((Some(actual), Some(avail)))
    })
}

/// `ksys::pager::pager_query_dirty` under the memory locks (a frame of its own: KT13).
#[inline(never)]
fn query_dirty_in(
    s: &mut UserState,
    (me, space): (u64, &mut dyn kcore::usercopy::SpaceAt),
    a: [u64; 6],
) -> Result<(u64, u64), Status> {
    ksys::pager::pager_query_dirty(s, space, &mut crate::vmofam::Session::call(), me, a)
}

/// `pager_writeback_begin(pager, vmo, offset, length) -> pages` (T317): the write permission goes off every mapping of the pages, and the harts that ran
/// them drop their translations, before the call answers. The first section puts the pages in transit and marks the VMO; the walk takes the write
/// permission away a space at a time, with a switch point between (T335 C, `ksys::walks`); its end takes the mark down.
#[inline(never)] // (a frame of its own, not folded into `process_call`: KT13, T172)
pub(super) fn pager_writeback_begin_call(a: [u64; 6]) -> Reply {
    let mut w = ksys::VmoWalk::EMPTY;
    let started = locked_state(|s| {
        let me = caller_pid(s)?;
        // (room for the VMO's walker first: a call the walk refuses meanwhile lends to this thread and waits, OD284)
        super::fence::reserve(&mut s.walkers, 1)?;
        let n = ksys::pager::pager_writeback_start(
            s,
            &mut crate::vmofam::Session::call(),
            me,
            a,
            &mut w,
        )?;
        if n > 0 {
            super::fence::register(&mut s.walkers, &[w.vmo()]);
        }
        Ok(n)
    });
    match started {
        Ok(n) => {
            if n > 0 {
                walk_run(w);
            }
            Ok((Some(n), None))
        }
        Err(e) => bad(e),
    }
}

/// `pager_writeback_done(pager, vmo, offset, length) -> pages` (T317).
#[inline(never)] // (a frame of its own, not folded into `process_call`: KT13, T172)
pub(super) fn pager_writeback_done_call(a: [u64; 6]) -> Reply {
    locked_state(|s| -> Reply {
        let me = caller_pid(s).map_err(|e| (e, None, None))?;
        let n = ksys::pager::pager_writeback_done(s, &mut crate::vmofam::Session::call(), me, a)
            .map_err(|e| (e, None, None))?;
        Ok((Some(n), None))
    })
}

/// `pager_fail(pager, vmo, offset, length, status)` (MM9).
#[inline(never)] // (a frame of its own, not folded into `process_call`: KT13, T172)
pub(super) fn pager_fail_call(a: [u64; 6]) -> Reply {
    let r = locked_state(|s| -> Reply {
        let me = caller_pid(s).map_err(|e| (e, None, None))?;
        ksys::pager::pager_fail(s, &mut crate::vmofam::Session::call(), me, a)
            .map_err(|e| (e, None, None))?;
        Ok((None, None))
    });
    super::waits::wake_pager_waiters();
    r
}

/// `swap_attach(swap, pager, window, window_pages, slots, scope)` (T324, OD254): register a pager as a swap area. Every family is marked due for the swap-out
/// sweep afterwards (the pages it already has are candidates now).
#[inline(never)] // (a frame of its own, not folded into `process_call`: KT13, T172)
pub(super) fn swap_attach_call(a: [u64; 6]) -> Reply {
    let r = locked_state(|s| -> Reply {
        let me = caller_pid(s).map_err(|e| (e, None, None))?;
        ksys::swap::swap_attach(s, &mut crate::vmofam::Session::call(), me, a)
            .map_err(|e| (e, None, None))?;
        Ok((None, None))
    });
    if r.is_ok() {
        crate::vmofam::swap_mark_all_due();
    }
    r
}

/// `swap_done(pager, index, status)` (T324, OD254): the swap pager's answer to a request. The threads it ends the waits of are woken.
#[inline(never)] // (a frame of its own, not folded into `process_call`: KT13, T172)
pub(super) fn swap_done_call(a: [u64; 6]) -> Reply {
    let r = locked_state(|s| -> Reply {
        let me = caller_pid(s).map_err(|e| (e, None, None))?;
        ksys::swap::swap_done(s, &mut crate::vmofam::Session::call(), me, a)
            .map_err(|e| (e, None, None))?;
        Ok((None, None))
    });
    super::waits::wake_pager_waiters();
    r
}

/// `process_exception_channel(process) -> channel` and `job_exception_channel(job) -> channel` (EX2): the user end of the channel the kernel writes
/// the exceptions of that process's threads (or of the processes below that job) on.
#[inline(never)] // (a frame of its own, not folded into `process_call`: KT13, T172)
pub(super) fn exception_channel_call(a: [u64; 6], job: bool) -> Reply {
    locked_state(|s| -> Reply {
        let me = caller_pid(s).map_err(|e| (e, None, None))?;
        let _ht = super::htlocks::TableLocks::one(s, me); // (before the ledger's gate)
        let target = if job {
            ksys::exception::Target::Job(a[0])
        } else {
            ksys::exception::Target::Process(a[0])
        };
        let h = ksys::exception::exception_channel(s, &mut kmem::lazy_jobs(), me, target)
            .map_err(|e| (e, None, None))?;
        Ok((Some(h), None))
    })
}

/// Do what a decision about an exception comes to: wake a retried thread, end a process.
pub(super) fn act_on_resolution(r: Option<ksys::exception::Resolved>) {
    use ksys::exception::Resolved;
    match r {
        Some(Resolved::Retry { tid, wake }) => {
            if wake {
                super::wake::wake_id(tid);
            }
        }
        Some(Resolved::Kill { pid, code }) => request_kill(pid, code),
        Some(Resolved::Passed) | None => {}
    }
}

/// `exception_resume(exception, how)` (EX2): RETRY, NEXT or KILL.
#[inline(never)] // (a frame of its own, not folded into `process_call`: KT13, T172)
pub(super) fn exception_resume_call(a: [u64; 6]) -> Reply {
    let r = locked_state(|s| -> Result<ksys::exception::Resolved, ReplyErr> {
        let me = caller_pid(s).map_err(|e| (e, None, None))?;
        ksys::exception::exception_resume(s, &mut kmem::lazy_jobs(), me, a[0], a[1])
            .map_err(|e| (e, None, None))
    })?;
    act_on_resolution(Some(r));
    Ok((None, None))
}

/// `thread_suspend(thread)` (EX1): raise the thread's suspend count. It stops at its next return to user mode (a thread running user code on
/// another hart is reached by the same kick as a kill), or where it is if it is blocked in a call.
#[inline(never)] // (a frame of its own, not folded into `process_call`: KT13, T172)
pub(super) fn thread_suspend_call(a: [u64; 6]) -> Reply {
    let (tid, raised) = locked_state(|s| -> Result<(Tid, bool), ReplyErr> {
        let me = caller_pid(s).map_err(|e| (e, None, None))?;
        let (tid, raised) =
            ksys::thread_suspend(s, me, thread::current(), a[0], thread::is_blocked)
                .map_err(|e| (e, None, None))?;
        // (KSC2: the suspend's marks are made; the word of the thread's process moves, and the harts that run a thread of it are kicked)
        if let Some(pid) = s.pid_of(tid) {
            if let Some(p) = s.procs.get(&pid) {
                crate::smp::raise_attention(p.aspace.attention(), pid, true, || ());
            }
        }
        Ok((tid, raised))
    })?;
    if !raised {
        // (the target was not blocked when it was looked at and may have gone on to block past its look at the flag: the flag is set, so a wake, made with the
        // object lock let go, makes it look again; see `thread_suspend_hot`)
        super::wake::wake_id(tid);
    }
    Ok((None, None))
}

/// `thread_resume(thread)` (EX1): lower the count; at 0 the thread runs again (a parked one is woken).
#[inline(never)] // (a frame of its own, not folded into `process_call`: KT13, T172)
pub(super) fn thread_resume_call(a: [u64; 6]) -> Reply {
    let (tid, wake) = locked_state(|s| -> Result<(Tid, bool), ReplyErr> {
        let me = caller_pid(s).map_err(|e| (e, None, None))?;
        ksys::thread_resume(s, me, thread::current(), a[0]).map_err(|e| (e, None, None))
    })?;
    if wake {
        super::wake::wake_id(tid);
    }
    Ok((None, None))
}

/// The user registers of a stopped thread, in the GENERAL layout, into `out`: its starting image if it has not run, else its saved frame. False when
/// there is neither. (Written in place: a register image is a quarter of a KiB, and a frame holds one copy of it, not one per path: KT13.)
#[inline(never)]
fn general_into(
    s: &UserState,
    tid: Tid,
    frame: Option<*mut crate::trap::TrapFrame>,
    out: &mut [u64; 32],
) -> bool {
    // (the starting image, or a write the thread has not applied yet, which is what it will have; else the saved frame: all read under the thread's lock,
    // with "stopped" checked again in the same hold, so a resume (which takes that lock) cannot land between the check and the read, TTB3)
    s.with_thread(tid, |t| {
        if let Some(image) = t.initial_regs.as_deref() {
            *out = *image;
            return true;
        }
        if let Some(g) = t.pending_regs().and_then(|p| p.general.as_ref()) {
            *out = *g;
            return true;
        }
        let Some(frame) = frame else {
            return false;
        };
        if !t.suspend().is_some_and(|s| s.stopped()) {
            return false;
        }
        // SAFETY: the thread is stopped in the kernel after a trap from user mode (checked above, under its lock), so the frame at the top of its kernel stack
        // is its saved registers and is mapped. A thread whose wait just ended writes its reply before it parks, so a read in that window can see old and new
        // register values mixed (T241, part 2: not corruption).
        *out = unsafe { (*frame).general() };
        true
    })
    .unwrap_or(false)
}

/// `thread_read_state(thread, kind, buffer, length)` and `thread_write_state(...)` (EX1): the registers of a thread that has stopped. The
/// layouts are in `abi::thread_state`; `length` must be exactly the layout's size (VECTOR: 32 + 32 `vlenb` bytes).
#[allow(clippy::arithmetic_side_effects)]
// INVARIANT: vlenb is a small power of two (at most 8 KiB), so the layout's size is far below u64::MAX
#[inline(never)] // (a frame of its own, not folded into `process_call`: KT13, T172)
pub(super) fn thread_state_call(a: [u64; 6], write: bool) -> Reply {
    use abi::thread_state as ts;
    let (kind, buf, len) = (a[1], a[2], a[3]);
    let want = match kind {
        ts::GENERAL => (ts::GENERAL_WORDS * 8) as u64,
        ts::FP => (ts::FP_WORDS * 8) as u64,
        ts::VECTOR => match crate::fp::vector_vlenb() {
            Some(n) => (ts::VECTOR_HEADER_WORDS * 8 + 32 * n) as u64,
            None => return bad(Status::NotSupported),
        },
        ts::CFI => return bad(Status::NotSupported), // (HD5: reserved)
        _ => return bad(Status::InvalidArgs),
    };
    if len != want {
        return bad(Status::InvalidArgs);
    }
    locked_state(|s| -> Reply {
        let me = caller_pid(s).map_err(|e| (e, None, None))?;
        let (tid, _) = ksys::thread_state_target(s, me, thread::current(), a[0], write)
            .map_err(|e| (e, None, None))?;
        // (before the memory locks: the frame lookup takes the big lock, which must not be taken under a later lock)
        let frame_ptr = thread::user_frame_ptr(tid);
        if write {
            state_write(s, me, tid, kind, buf, len as usize, frame_ptr)
        } else {
            state_read(s, me, tid, kind, buf, frame_ptr)
        }
    })
}

/// The first `N` little-endian words of `b` (a layout of whole words; the caller checked its length): on the stack, nothing allocated.
fn le_array<const N: usize>(b: &[u8]) -> [u64; N] {
    let mut out = [0u64; N];
    for (o, c) in out.iter_mut().zip(b.as_chunks::<8>().0) {
        *o = u64::from_le_bytes(*c);
    }
    out
}

/// The little-endian words of `b` into `out`, as many as both have.
fn le_into(b: &[u8], out: &mut [u64]) {
    for (o, c) in out.iter_mut().zip(b.as_chunks::<8>().0) {
        *o = u64::from_le_bytes(*c);
    }
}

/// `words` as little-endian bytes in a buffer reserved first: NO_MEMORY, with nothing done, when there is no room (T248).
fn words_to_bytes(words: &[u64]) -> Result<alloc::vec::Vec<u8>, Status> {
    let mut bytes = alloc::vec::Vec::new();
    bytes
        .try_reserve_exact(words.len().saturating_mul(8))
        .map_err(|_| Status::NoMemory)?;
    for w in words {
        bytes.extend_from_slice(&w.to_le_bytes());
    }
    Ok(bytes)
}

#[inline(never)]
fn state_write(
    s: &mut UserState,
    me: u64,
    tid: Tid,
    kind: u64,
    buf: u64,
    len: usize,
    frame_ptr: Option<*mut crate::trap::TrapFrame>,
) -> Reply {
    use abi::thread_state as ts;
    let _ = frame_ptr;
    // (the memory locks are held for the copy only: writing FP or vector state charges the job, which takes them itself)
    let data = match copy_state_in(s, me, buf, len) {
        Ok(data) => data,
        Err(e) => return bad(e),
    };
    // (the two fixed layouts become words; the vector layout is written as bytes: it can be large and its allocation was the copy's)
    // A thread that has not run is written through its starting image. One that has is parked at the return to user mode holding a `&mut` to its
    // own frame, so nobody else writes the frame: the write is left for it (`pending_regs`) and it applies it itself when it wakes.
    // (P16, TTB3: the check that the thread is stopped and parked, the write, and the flag are one hold of the target's lock: `thread_resume` and the thread's own
    // unpark take the same lock, so the thread cannot run between them. The job that pays for FP and vector state is looked up before, with the object lock)
    let job = job_of(s, tid);
    let r = match kind {
        ts::GENERAL => write_general(s, tid, &data),
        ts::FP => write_fp_state(s, tid, job, &data),
        _ => write_vec_state(s, tid, job, &data),
    };
    match r {
        Ok(()) => Ok((None, None)),
        Err(e) => bad(e),
    }
}

/// The bytes of `thread_write_state` copied from the caller's buffer, under its address-space lock and the memory locks.
#[inline(never)]
fn copy_state_in(
    s: &mut UserState,
    me: u64,
    buf: u64,
    len: usize,
) -> Result<alloc::vec::Vec<u8>, Status> {
    let mut own = AsLocks::one(s, me);
    if !own.holds(me) {
        return Err(Status::BadState);
    }
    let mut mem = crate::vmofam::Session::call();
    kcore::usercopy::copy_from_user_in(&mut *own, &mut mem, buf, len)
}

/// The write's check (P16): the target is stopped and parked at the return to user mode, under its lock.
fn writable(t: &ksys::Locked<'_>) -> Result<(), Status> {
    if t.suspend().is_some_and(|s| s.stopped() && s.parked()) {
        Ok(())
    } else {
        Err(Status::BadState)
    }
}

/// A GENERAL write: into the starting image of a thread that has not run, else left for the thread to apply (`pending_regs`).
/// (the words are decoded where they go, not into a copy on the stack first: KT13)
#[inline(never)]
fn write_general(s: &UserState, tid: Tid, data: &[u8]) -> Result<(), Status> {
    // the pc (word 31) is a user address, on a 2-byte boundary
    let pc = data
        .get(31 * 8..32 * 8)
        .and_then(|b| <[u8; 8]>::try_from(b).ok())
        .map_or(0, u64::from_le_bytes);
    if !(abi::user::BASE..abi::user::TOP).contains(&pc) || pc & 1 != 0 {
        return Err(Status::InvalidArgs);
    }
    s.with_thread(tid, |t| {
        writable(t)?;
        if let Some(image) = t.initial_regs.as_deref_mut() {
            le_into(data, image);
        } else {
            // (the record is made at an R point: no room is NO_MEMORY, with nothing written)
            let p = t.pending_regs_entry()?;
            le_into(data, p.general.insert([0; 32]));
        }
        Ok(())
    })
    .unwrap_or(Err(Status::BadState))
}

/// An FP write (the record of a thread that ran is made first, at an R point). `FP.*` keeps the object lock until OLF2, taken before the thread's lock.
#[inline(never)]
fn write_fp_state(
    s: &UserState,
    tid: Tid,
    job: Option<kcore::job::JobId>,
    data: &[u8],
) -> Result<(), Status> {
    let g: [u64; 33] = le_array(data);
    s.with_thread(tid, |t| {
        writable(t)?;
        let ran = t.initial_regs.is_none();
        if ran {
            t.pending_regs_entry()?;
        }
        if !crate::fp::write_fp(tid, job, &g) {
            return Err(Status::Quota);
        }
        if ran {
            if let Ok(p) = t.pending_regs_entry() {
                p.fp = true;
            }
        }
        Ok(())
    })
    .unwrap_or(Err(Status::BadState))
}

/// A VECTOR write (as `write_fp_state`).
#[inline(never)]
fn write_vec_state(
    s: &UserState,
    tid: Tid,
    job: Option<kcore::job::JobId>,
    data: &[u8],
) -> Result<(), Status> {
    s.with_thread(tid, |t| {
        writable(t)?;
        let ran = t.initial_regs.is_none();
        if ran {
            t.pending_regs_entry()?;
        }
        if !crate::fp::write_vec(tid, job, data) {
            return Err(Status::Quota);
        }
        if ran {
            if let Ok(p) = t.pending_regs_entry() {
                p.vec = true;
            }
        }
        Ok(())
    })
    .unwrap_or(Err(Status::BadState))
}

#[inline(never)]
fn state_read(
    s: &mut UserState,
    me: u64,
    tid: Tid,
    kind: u64,
    buf: u64,
    frame_ptr: Option<*mut crate::trap::TrapFrame>,
) -> Reply {
    use abi::thread_state as ts;
    let bytes = match kind {
        ts::GENERAL => general_bytes(s, tid, frame_ptr),
        ts::FP => fp_bytes(tid),
        _ => crate::fp::read_vec(tid).ok_or(Status::NoMemory),
    };
    match bytes {
        Ok(bytes) => copy_state_out(s, me, buf, &bytes),
        Err(e) => bad(e),
    }
}

/// A stopped thread's GENERAL registers as the layout's bytes.
#[inline(never)]
fn general_bytes(
    s: &UserState,
    tid: Tid,
    frame_ptr: Option<*mut crate::trap::TrapFrame>,
) -> Result<alloc::vec::Vec<u8>, Status> {
    let mut g = [0u64; 32];
    if !general_into(s, tid, frame_ptr, &mut g) {
        return Err(Status::BadState);
    }
    words_to_bytes(&g)
}

/// A thread's FP registers as the layout's bytes.
#[inline(never)]
fn fp_bytes(tid: Tid) -> Result<alloc::vec::Vec<u8>, Status> {
    words_to_bytes(&crate::fp::read_fp(tid))
}

/// The bytes of `thread_read_state` copied to the caller's buffer, under its address-space lock and the memory locks.
#[inline(never)]
fn copy_state_out(s: &mut UserState, me: u64, buf: u64, bytes: &[u8]) -> Reply {
    let mut own = AsLocks::one(s, me);
    if !own.holds(me) {
        return Err((Status::BadState, None, None));
    }
    let mut mem = crate::vmofam::Session::call();
    kcore::usercopy::copy_to_user_in(&mut *own, &mut mem, buf, bytes)
        .map_err(|e| (e, None, None))?;
    Ok((None, None))
}

// ---- jobs (S4.5, OD56-OD58) ----

/// The priority a thread created by the calling thread inherits: the caller's own base if it is a user thread, else
/// the default (10).
pub(super) fn creator_prio(s: &UserState) -> u8 {
    let me = thread::current();
    if s.pid_of(me).is_some() {
        thread::priority_of(me).unwrap_or(10)
    } else {
        10
    }
}

/// The kernel thread behind a thread handle with `need`, and the process it belongs to.
pub(super) fn thread_target(
    s: &UserState,
    me: u64,
    h: u64,
    need: Rights,
) -> Result<(Tid, u64), ReplyErr> {
    ksys::thread_target(&s.reg, &s.procs, s.parts, me, thread::current(), h, need)
        .map_err(|e| (e, None, None))
}

/// `thread_set_sched(thread, priority, flags)`: set a thread's base priority (1 to 63) and flags (bit 0: round robin
/// within its level). Needs MANAGE on the handle (none for 0, the caller), and the priority may not exceed the
/// thread's job's `max_prio`.
#[inline(never)] // (a frame of its own, not folded into `process_call`: KT13, T172)
pub(super) fn thread_set_sched(a: [u64; 6]) -> Reply {
    locked_state(|s| -> Reply {
        let me = caller_pid(s).map_err(|e| (e, None, None))?;
        let (tid, prio, flags) = ksys::thread_set_sched_target(
            &s.reg,
            &s.procs,
            &mut kmem::lazy_jobs(),
            me,
            s.parts,
            thread::current(),
            a,
        )
        .map_err(|e| (e, None, None))?;
        // (an atomic of the thread's own part: no lock)
        s.with_part(tid, |p| {
            p.sched_flags
                .store(flags, core::sync::atomic::Ordering::Relaxed)
        });
        thread::set_priority(tid, prio);
        Ok((None, None))
    })
}

/// `job_set_sched(job, max_prio, rt_budget_ns, cpu_weight)`: needs SET_LIMITS. No value may exceed the parent job's;
/// lowering `max_prio` lowers the base priority of every thread in the job and below that is above it.
#[inline(never)] // (a frame of its own, not folded into `process_call`: KT13, T172)
pub(super) fn job_set_sched(a: [u64; 6]) -> Reply {
    locked_state(|s| -> Reply {
        let me = caller_pid(s).map_err(|e| (e, None, None))?;
        match job_set_limits_in(s, me, a) {
            Ok(job) => {
                cap_priorities(s, job);
                Ok((None, None))
            }
            Err(e) => bad(e),
        }
    })
}

/// `job_set_sched`'s change to the ledger, and the scheduler's mirror of every job's RT budget. (The job's lock is held only while the ledger is read:
/// `thread::priority_of` takes the big kernel lock, which comes before it.)
#[inline(never)]
fn job_set_limits_in(s: &UserState, me: u64, a: [u64; 6]) -> Result<kcore::job::JobId, Status> {
    // (the handle before the ledger: OBJ comes before the ledger's gate, so the call enters the ledger's gate for its change alone)
    let job = ksys::job_set_sched(&s.reg, &s.procs, &mut kmem::lazy_jobs(), me, a)?;
    let mut jobs_g = kmem::jobs();
    thread::job_sched().sync_budgets(jobs_g.parts().jobs);
    Ok(job)
}

/// PR1: the threads of `job` and everything below it are held to the maximum their own job now allows. One thread at a time, in the caller's
/// critical section: nothing is collected, so the call cannot fail for want of memory (T248).
#[inline(never)]
fn cap_priorities(s: &UserState, job: kcore::job::JobId) {
    // (a walk of the thread table's shards under a pin, TTB3: a thread's pid is immutable, so no thread lock is taken)
    s.parts.each(&mut |tid, p| {
        let max = {
            let mut jobs_g = kmem::jobs();
            let jobs = jobs_g.parts();
            let Some(pj) = s.procs.get(&p.pid()).map(|p| p.job) else {
                return;
            };
            match jobs.jobs.sched(pj) {
                Some(l) if jobs.jobs.is_within(pj, job) => l.max_prio,
                _ => return,
            }
        };
        if thread::priority_of(tid).is_some_and(|now| now > max) {
            thread::set_priorities(&[(tid, max)]);
        }
    });
}

/// `job_kill(job, code)`: end every process in the job and its descendants with exit code
/// `code` and forbid new processes and threads there (their limits become 0). Needs KILL. A
/// caller inside the job ends too, last.
#[inline(never)] // (a frame of its own, not folded into `process_call`: KT13, T172)
pub(super) fn job_kill(a: [u64; 6]) -> Reply {
    let code = a[1] as i32;
    let (mut walk, me_inside, me) = locked_state(|s| -> Result<(_, bool, u64), ReplyErr> {
        let me = caller_pid(s).map_err(|e| (e, None, None))?;
        let (walk, me_inside) =
            ksys::job_kill_begin(&s.reg, &s.procs, &mut kmem::lazy_jobs(), me, Handle(a[0]))
                .map_err(|e| (e, None, None))?;
        Ok((walk, me_inside, me))
    })?;
    // (a cursor on the job and the process id, one victim per step (LGS3): no list is made, so nothing here can be refused for want of memory,
    // and a step costs the same however many other processes exist. The handle is looked at again at every step: a victim's teardown can let go
    // of the big lock, the caller's other threads can close the handle, and a job id is reused once its job is gone. The loop runs to the walk's
    // end, which gives back the use of the job the walk stands on)
    while let Some(pid) = locked_state(|s| {
        ksys::job_kill_next(
            &s.reg,
            &s.procs,
            &mut kmem::lazy_jobs(),
            me,
            Handle(a[0]),
            &mut walk,
        )
    }) {
        // (each kill allocates nothing: T257)
        request_kill(pid, code);
        // (KW1, AC7: a preemption point between two victims; a kill is a mark set once and wakes, so a victim seen twice is killed once, J1, J2)
        irq::window();
    }
    if me_inside {
        exit_process(code);
    }
    Ok((None, None))
}

/// Where a new process's `thread_spawn` stacks start looking for a gap (HD2): a random page in the lower half of the stack arena (first fit from its
/// base when the kernel does not randomise).
#[allow(clippy::arithmetic_side_effects)] // INVARIANT: the draw is below half the arena's pages, so the sum stays inside the arena
pub(super) fn random_stack_hint() -> u64 {
    let half = (abi::user::STACK_ARENA_END - abi::user::STACK_ARENA_BASE) / 4096 / 2;
    abi::user::STACK_ARENA_BASE + crate::entropy::placement_below(half) * 4096
}
