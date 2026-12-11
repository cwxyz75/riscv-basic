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
pub(super) fn process_call(n: usize, a: [u64; 6], cx: Option<&mut super::call::CallCx>) -> Reply {
    if let Some(cx) = cx {
        return mem_process_call(cx, n, a);
    }
    match n {
        nr::PROCESS_CREATE => process_create(a),
        nr::JOB_SET_SCHED => job_set_sched(a),
        nr::THREAD_SET_SCHED => thread_set_sched(a),
        nr::JOB_KILL => job_kill(a),
        nr::PROCESS_SELF
        | nr::PROCESS_CLONE_HANDLES
        | nr::OBJECT_GET_INFO
        | nr::OBJECT_SET_NAME => process_table_call(n, a),
        _ => process_call_more(n, a),
    }
}

/// The memory calls of `process_call` (OMM3: they run with **no `OBJ0`**, over the call's context `cx`, which `trap::dispatch_call` passes them: `trap::mem_route`
/// says which). A frame of its own (KT13).
#[inline(never)]
fn mem_process_call(cx: &mut super::call::CallCx, n: usize, a: [u64; 6]) -> Reply {
    match n {
        nr::RESOURCE_SWAP | nr::PROCESS_SYNC_ICACHE | nr::VMO_CREATE_CHILD => {
            mem_table_call(cx, n, a)
        }
        nr::PROCESS_MAP | nr::PROCESS_CLONE_REGION => process_map_call(cx, n, a),
        nr::PROCESS_MAP_INFO => map_info_call(cx, a),
        nr::PROCESS_UNMAP => process_unmap_call(cx, a),
        nr::PROCESS_PROTECT => process_protect_call(cx, n, a),
        nr::VMO_DECOMMIT | nr::VMO_SET_SIZE => vmo_range_call(cx, n, a),
        _ => mem_pager_call(cx, n, a),
    }
}

/// `mem_process_call`'s pager and swap calls (a frame of its own: KT13).
#[inline(never)]
fn mem_pager_call(cx: &mut super::call::CallCx, n: usize, a: [u64; 6]) -> Reply {
    match n {
        nr::PAGER_CREATE => pager_create_call(cx, a),
        nr::PAGER_SUPPLY => pager_supply_call(cx, a),
        nr::PAGER_FAIL => pager_fail_call(cx, a),
        nr::SWAP_ATTACH => swap_attach_call(cx, a),
        nr::SWAP_DONE => swap_done_call(cx, a),
        nr::PAGER_QUERY_DIRTY => pager_query_dirty_call(cx, a),
        nr::PAGER_WRITEBACK_BEGIN => pager_writeback_begin_call(cx, a),
        nr::PAGER_WRITEBACK_DONE => pager_writeback_done_call(cx, a),
        _ => bad(Status::BadSyscall),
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
    /// The call runs with no object lock (ORG4), so a thread's name is read and written in its record directly, and the caller's own thread is `current_tid`.
    direct: bool,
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
    /// The machine of a call that runs with no object lock (`object_get_info`'s topics that read no process, `object_set_name`): the names of threads are
    /// the thread records' atomics, read and written in the call.
    pub(super) fn direct() -> KernelMachine {
        let mut m = KernelMachine::default();
        m.direct = true;
        m.current_tid = thread::current();
        m
    }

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
        if self.direct {
            return thread::user_name(tid);
        }
        self.label().filter(|(t, _)| *t == tid).map(|(_, n)| n)
    }
    fn set_thread_name(&mut self, tid: kcore::sched::Tid, name: kcore::name::DisplayName) -> bool {
        if self.direct {
            return thread::set_user_name(tid, name);
        }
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

/// Where a memory call's section reaches its address spaces (OMM3).
#[derive(Clone, Copy)]
enum Sp<'a> {
    /// None.
    None,
    /// The spaces call `n`'s handles name (`ksys::call_spaces_with`), resolved in the section with no lock (`AsLocks::of_cx`).
    Call(usize, &'a [u64; 6]),
    /// Process `pid`'s (a step's target named by the call's begin, or the caller's own).
    One(u64),
}

/// A section of a memory call with **no `OBJ0`** (OMM3, OD276, PT2): interrupts off (as under the object lock before), the caller's `HT` when `ht` (a section
/// that inserts a handle in the caller's table: the order puts `HT` first), the address spaces `sp` names (found in the process table's index with no lock: a
/// walker's share each; at most two, ascending), then the memory session; `f` gets the call's context (`ksys::CallCtx`: the caller from `cx`, its table looked
/// up with no lock, the other processes from their headers). Nothing is held when it returns. A frame of its own (KT13).
#[inline(never)]
fn call_section<R>(
    cx: &mut super::call::CallCx,
    (ht, sp): (bool, Sp<'_>),
    f: impl FnOnce(&mut ksys::CallCtx<'_, kmem::DirectMap, KernelMachine>) -> R,
) -> R {
    let was = irq::save_and_disable();
    let pid = cx.pid;
    let (objs, caller) = cx.split();
    let ht = if ht {
        super::htlocks::TableLocks::of_cell(caller.handles)
    } else {
        super::htlocks::TableLocks::none()
    };
    let mut held = match sp {
        Sp::None => AsLocks::none(),
        Sp::Call(n, a) => AsLocks::of_cx(objs.registry_for_call(), caller.handles, pid, n, a),
        Sp::One(p) => AsLocks::of(p),
    };
    let r = call_section_in(objs, (caller.handles, caller.job, pid), &mut held, f);
    // (the spaces before the table: the order they were taken in, reversed)
    drop(held);
    drop(ht);
    irq::restore(was);
    r
}

/// `call_section`'s context and session (a frame of its own, KT13: the holds are the caller's).
#[inline(never)]
fn call_section_in<R>(
    objs: ipc::Kobjs<'_>,
    (handles, job, pid): (&klock::htcell::HtCell, JobId, u64),
    held: &mut ksys::Spaces,
    f: impl FnOnce(&mut ksys::CallCtx<'_, kmem::DirectMap, KernelMachine>) -> R,
) -> R {
    let mut machine = KernelMachine::default();
    let mut mem = crate::vmofam::Session::call();
    let mut ctx = ksys::CallCtx {
        objs,
        handles: Some(handles),
        procs: &super::Index,
        pid,
        job,
        spaces: held,
        mem: &mut mem,
        machine: &mut machine,
    };
    f(&mut ctx)
}

/// A memory-only section (OMM3: the sections after a memory call's begin, a walk's next and end, the copy sync's): interrupts off, no address space, no object, no
/// process table, no `OBJ0`; the memory session alone, a call's (`local` false: a pager need goes to the store's slot) or a local one (the copy sync's, a
/// look's abandonment). A frame of its own (KT13).
#[inline(never)]
fn mem_section<R>(local: bool, f: impl FnOnce(&mut ksys::MemCtx<'_, kmem::DirectMap>) -> R) -> R {
    let was = irq::save_and_disable();
    let mut mem = if local {
        crate::vmofam::Session::local()
    } else {
        crate::vmofam::Session::call()
    };
    let r = f(&mut ksys::MemCtx { mem: &mut mem });
    drop(mem);
    irq::restore(was);
    r
}

/// Has the caller's process been killed (P3, OMM3: its cell's `ending()` bit 0, read with no lock)? A step of an unmap or a protect stops then; the end still runs.
fn caller_killed(cx: &super::call::CallCx) -> bool {
    cx.aspace().ending() & 1 != 0
}

/// `process_map_info` (T208): the record of the mapping at or after an address, with the count of its committed pages made in slices (KW1). Three kinds of section, each
/// under the locks it needs and no lock between them, and none takes `OBJ0` (OMM3): the first resolves the handle and reads the target's space (its `AS` lock alone,
/// T335); each slice counts at most `MAP_INFO_SLICE_LEAVES` leaves of the VMO's page index under its family's lock alone (a memory-only section), and is followed by
/// a switch point (`irq::window`); the last writes the record to the caller's buffer under the caller's space lock. A mapping unmapped between slices ends the count
/// with what it had (the VMO's id is never valid again): the answer is a statistic and is not one instant's.
#[inline(never)]
fn map_info_call(cx: &mut super::call::CallCx, a: [u64; 6]) -> Reply {
    let me = cx.pid;
    let mut call = ksys::MapInfoCall::default();
    // (the first section: the handle resolved first, then the target's space alone, T335; the copy-on-write sync is the call's tail's, which every call runs)
    if let Err(e) = call_section(cx, (false, Sp::Call(nr::PROCESS_MAP_INFO, &a)), |c| {
        ksys::map_info_begin(c, &a, &mut call)
    }) {
        return bad(e);
    }
    while !mem_section(false, |m| ksys::map_info_count(m, &mut call)) {
        irq::window(); // (the switch point: nothing is held)
    }
    match call_section(cx, (false, Sp::One(me)), |c| {
        ksys::map_info_finish(c, &call)
    }) {
        Ok((a1, a2)) => Ok((a1, a2)),
        Err(e) => bad(e),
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

/// `vmo_decommit` and `vmo_set_size` (T207 PR 3a, 3d): the pages go a batch at a time, and each batch in three parts under different locks, with nothing
/// held between them: **A** the frames leave the VMO's index (memory locks only; from here a fault sees zeros), **B** each process that maps the span
/// has it cleared, one address space at a time, found by the VMO's list of mappings, **C** every hart drops its translations and the frames go back.
/// There is a switch point between batches. The VMO is busy from the first part to the last (`Vmos::range_end`, always run); a failure in the middle
/// leaves the batches before it done. No part takes `OBJ0` (OMM3): the begin resolves the handle with no lock and reads the mapping processes' jobs from their
/// headers (P5); every later part is a memory-only section (P4).
#[inline(never)] // (KT13: its batch of frames must not sit in the frame of a caller on every call's path)
fn vmo_range_call(cx: &mut super::call::CallCx, n: usize, a: [u64; 6]) -> Reply {
    let call = match call_section(cx, (false, Sp::None), |c| ksys::vmo_range_begin(c, n, a)) {
        Ok(Some(c)) => c,
        Ok(None) => return Ok((None, None)),
        Err(e) => return bad(e),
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
    mem_section(false, |m| ksys::vmo_range_take(m, call, batch))?;
    // B (a failure here stops the walk, not the batch: C still runs, or the frames taken would never go back)
    range_walk(n, call, batch);
    // C
    mem_section(false, |m| ksys::vmo_range_finish(m, n, call, batch))
}

/// Part B of `vmo_range_call`: each process that maps the batch's span has it cleared, one address space (and one node of the family) at a time, found
/// by the walk over the VMO's list of mappings (T335 A), in steps of the walker's budget with a preemption point at each `NotYet` (ASF1). A frame of
/// its own (KT13).
#[inline(never)]
fn range_walk(n: usize, call: ksys::RangeCall, batch: &mut ksys::RangeBatch) {
    loop {
        let visit = match mem_section(false, |m| ksys::vmo_range_next_owner(m, call, batch)) {
            WalkStep::Visit(v) => v,
            // (the step's budget is spent, KW1: nothing is held; a preemption point, then the walk goes on from its cursor)
            WalkStep::NotYet => {
                irq::window();
                continue;
            }
            WalkStep::Done => return,
        };
        // (a section of the owner's `AS` and the family's lock alone, no object lock: OSP5 item 3)
        visit_section(visit.owner, VisitKind::Call, |owners, mem, machine| {
            ksys::vmo_range_unmap_in(owners, mem, machine, (n, batch), visit)
        });
    }
}

/// The end of `vmo_range_call` (whether the call kept pages of a pager's VMO that were dirty): the VMO is no longer busy; for a shrink that ran to its end, the pages it took from a pager's VMO are not there to be
/// supplied, so the waits for them end (T317). A memory-only section (OMM3), then the waits under the pager's `OBJ` alone. A frame of its own (KT13).
#[inline(never)]
fn range_finish_call(call: ksys::RangeCall, ok: bool) -> bool {
    let (kept, ending) = mem_section(false, |m| {
        let f = m.mem.fam(call.id);
        let kept = f.vmos.range_end(f.mm, f.jobs, call.id, ok);
        let ending = if ok {
            ksys::pager::pager_shrunk(&mut *m.mem, call.id)
        } else {
            None
        };
        (kept, ending)
    });
    // (OMM1: the waits for the pages the shrink took end after the family's section, under the pager's `OBJ` alone)
    if let (Some(e), Some(mut env)) = (ending, super::pagers::KernelEnv::new()) {
        ksys::pager::end_waits(&mut env, &e);
    }
    kept
}

/// A walk over a VMO's mappings that a call's first section began (T335 C, `ksys::walks`: a SNAPSHOT's, a supply's, a writeback's), a space at a
/// time: the next space under the family's lock alone (a memory-only section, OMM3), then its visit holding that space's `AS` lock alone (and the shootdown of the
/// harts that ran it before the locks go), a switch point between two visits, never two spaces at once; then the walk's end (a supply's is the supply's own last
/// section). It runs to its end whatever became of the caller: the mark it took down would otherwise stay. A frame of its own (KT13).
#[inline(never)]
pub(super) fn walk_run(mut w: ksys::VmoWalk) {
    loop {
        let v = match mem_section(false, |m| ksys::walks::walk_next_in(m, &mut w)) {
            WalkStep::Visit(v) => v,
            // (the step's budget is spent, KW1: a preemption point with nothing held, then on from the cursor)
            WalkStep::NotYet => {
                irq::window();
                continue;
            }
            WalkStep::Done => break,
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
        mem_section(false, |m| ksys::walks::walk_end_in(m, &w));
        // (the threads the walk held off are woken, and their lends to this thread go)
        if let ksys::WalkEnd::Snapshot { source, child } = w.end {
            super::fence::ended(&[source, child]);
        } else {
            super::fence::ended(&[w.vmo()]);
        }
    }
}

/// The walk of a SNAPSHOT a call's section made (`(source, child)`, its fence up): begun in a memory-only section of its own, then `walk_run`. A frame of its own
/// (KT13).
#[inline(never)]
fn snapshot_run(sc: (u64, u64)) {
    let mut w = ksys::VmoWalk::EMPTY;
    mem_section(false, |m| ksys::walks::snapshot_walk_begin(m, sc, &mut w));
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
        objs: kcore::ipc::Kobjs::new(&s.reg, &mut s.sec),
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
    /// A switch point (`thread::preempt_point`, no lock held: OMM3): a page fault's pass, which takes no interrupt on top of the fault's frame.
    Switch,
    /// A preemption point (`irq::window()`): a system call's pass.
    Window,
}

impl Between {
    /// The point between two steps.
    fn point(self) {
        match self {
            Between::Nothing => {}
            Between::Switch => switch_point(),
            Between::Window => irq::window(),
        }
    }
}

/// A switch point on a page fault's path (X7, OMM3: a defined point with no lock held, where the switch a wake asked for is made; no interrupt is taken on
/// top of the fault's frame). Interrupts are off.
fn switch_point() {
    debug_assert!(
        crate::percpu::this().held.with(|h| h.is_empty()),
        "a switch point on a fault's path with a lock held"
    );
    thread::preempt_point();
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
        // (the requests go on the pagers' channels, and a pager found dead ends its waits: OMM1, under each area's `OBJ`, no `OBJ0`)
        super::pagers::swap_flush_all();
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
    // (OMM1: the area's state under its pager's `OBJ`, the family's `VMO` under it; no `OBJ0`. Interrupts off for the whole section, as the big lock's
    // had them: an idle hart runs the pass with them on (`thread::idle_main`), and a family section opened under the `OBJ` take ends after it, so the
    // `OBJ` guard's own disable does not cover it (smoke 48891454581))
    irq::off(|| match super::pagers::KernelEnv::new() {
        Some(env) => {
            let mut mem = crate::vmofam::Session::local();
            ksys::swap::swap_out_stage(&env, &mut mem, vmo, page, pfn)
        }
        None => {
            let mut mem = crate::vmofam::Session::local();
            kcore::swap::out_abandon(&mut mem, vmo, page, pfn);
            kcore::swap::Stage::Full
        }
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
    if !kcore::swap::on() || super::lifecycle::killed_now().is_some() {
        return false;
    }
    // (a thread of a NONPAGED job is the swap service or what it waits on: the room it would wait for is made by the service's own answers, and it would wait for
    // itself. OMM3: the thread's process with no lock, its job from the process's header)
    let job = super::own_pid().and_then(|pid| ksys::Procs::job_of(&super::Index, pid));
    if job.is_some_and(|j| crate::kmem::jobs().jobs().is_nonpaged(j)) {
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
    let Some(area) = ksys::swap::room_area() else {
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

/// `vmo_create` with LARGE (T318, NT's `MEM_LARGE_PAGES`): the VMO is made and charged (its pages and its large pages, QUOTA when either limit is spent),
/// then each 2 MiB block is taken from the allocator, zeroed and entered in the VMO's index under its own sections, with a switch point between two blocks
/// (a 2 MiB zeroing is the unit of work the locks are held for, as `vmo_commit`'s chunk is), and the handle is made last. Nothing of the VMO is reachable
/// until then. A failure, or a caller that was killed meanwhile (seen at the next block), gives the VMO back with every frame and every charge. No section
/// takes `OBJ0` (OMM3): the begin and the finish are the call's sections (the finish's object made as `ipc::hot::vmo_object_create` makes one, under the caller's
/// `HT` for the insert), each block's a memory-only section. A refusal asks the collector for a pass (SFU7).
#[inline(never)]
pub(super) fn vmo_create_large_call(cx: &mut super::call::CallCx, a: [u64; 6]) -> Reply {
    // (the begin under the caller's `HT`: the paying job's handle is looked up and the VMO charged to it in one hold, so no close of the handle frees the job
    // between, OMM3; the VMO it makes holds a use of the job from there)
    let make = match large_asking(call_section(cx, (true, Sp::None), |c| {
        ksys::vmo_create_large_begin(c, &a)
    })) {
        Ok(m) => m,
        Err(e) => return bad(e),
    };
    let give_back = |e: Status| -> Reply {
        mem_section(false, |m| ksys::vmo_create_large_abort(&mut *m.mem, make));
        bad(e)
    };
    for block in 0..make.blocks {
        // (a caller that was killed stops the taking here, and the VMO is given back)
        if caller_killed(cx) {
            return give_back(Status::BadState);
        }
        if let Err(e) = large_asking(mem_section(false, |m| {
            ksys::vmo_create_large_step(&mut *m.mem, make, block)
        })) {
            return give_back(e);
        }
        // (the switch point: nothing is held; another hart takes the locks, and a thread that was woken runs)
        irq::window();
    }
    // (no `HT` held for the section: the object is made as `ksys::iodomain::make_object` makes one, which takes the caller's `HT` for the insert alone)
    let r = call_section(cx, (false, Sp::None), |c| {
        ksys::vmo_create_large_finish(c, make)
    });
    if let Err((e, _, _)) = r {
        if collector::refused_in_section(nr::VMO_CREATE, Some(e)) {
            collector::kick();
        }
    }
    r
}

/// A section of a LARGE `vmo_create` that may be refused: the collector is asked for a pass when it was (SFU7). A frame of its own (KT13).
#[inline(never)]
fn large_asking<R>(r: Result<R, Status>) -> Result<R, Status> {
    if let Err(e) = &r {
        if collector::refused_in_section(nr::VMO_CREATE, Some(*e)) {
            collector::kick();
        }
    }
    r
}

/// `process_map` and `process_clone_region` (T297, X4): a mapping of more than `ksys::TABLE_CHUNK_PAGES` pages has its page tables built (and charged) a
/// slice at a time, each under the target's address-space lock and the memory locks with the switch point between two slices; the mapping itself is then
/// made in one short section, and a failure of the call gives the slices back the same way. A sibling that maps into the range meanwhile adopts the tables
/// it needs (a table belongs to no region, and the charge is per table). Small mappings go straight to `mem_table_call` (ORG4's `Attempt::Small`, OMM3).
/// No section takes `OBJ0` (OMM3).
#[inline(never)]
fn process_map_call(cx: &mut super::call::CallCx, n: usize, a: [u64; 6]) -> Reply {
    if n == nr::PROCESS_MAP && a[5] & abi::map_flags::REPLACE != 0 {
        return process_replace_call(cx, a);
    }
    for _ in 0..MAP_ATTEMPTS {
        match map_attempt(cx, n, a) {
            Attempt::Done(r) => return r,
            Attempt::Small => return mem_table_call(cx, n, a),
            Attempt::Again => {}
        }
    }
    bad(Status::Retry)
}

/// One section of a replacement (T306) under the locks it needs, with no `OBJ0` (OMM3): `resolve` (the begin and the end, whose handles name the target)
/// resolves them first and holds the space they name (`ksys::call_spaces_with`: the target's, T335), else (a step, the abort) the target the begin named;
/// `f` gets the call's context.
#[inline(never)]
fn replace_section<R>(
    cx: &mut super::call::CallCx,
    resolve: Option<&[u64; 6]>,
    tpid: u64,
    f: impl FnOnce(&mut ksys::CallCtx<'_, kmem::DirectMap, KernelMachine>) -> Result<R, Status>,
) -> Result<R, Status> {
    let sp = match resolve {
        Some(a) => Sp::Call(nr::PROCESS_MAP, a),
        None => Sp::One(tpid),
    };
    call_section(cx, (false, sp), f)
}

/// `process_map` with REPLACE (T306, NT's `MEM_REPLACE_PLACEHOLDER`): a large mapping's page tables in slices first (as `process_map_call`), then the
/// regions in the range are marked replacing under the target's lock (every check is there; the handle resolved first, T335), their translations go a batch at a time under the
/// target's lock with a shootdown before it is let go and the switch point between batches (a sibling that touches the range meanwhile maps the old
/// page again, and the pass starts over), and the swap is one section: a sibling sees the old mapping or the new one, never a hole. A refusal anywhere
/// puts the old regions back as they were (all or nothing, KERNEL-V1-SPEC 3.5 as amended 2026-11-30).
#[inline(never)]
fn process_replace_call(cx: &mut super::call::CallCx, a: [u64; 6]) -> Reply {
    // (the tables: a large mapping's in slices, each a section of its own; `map_plan` checks nothing that the begin does not check again)
    let mut plan = match map_plan(cx, nr::PROCESS_MAP, a) {
        Ok(p) => p.map(|(p, _)| p),
        Err(e) => return bad(e),
    };
    if let Some(p) = plan.as_mut() {
        if let Err(e) = map_build(cx, p) {
            map_undo(cx, p);
            return bad(e);
        }
    }
    let r = replace_run(cx, a);
    if r.is_err() {
        if let Some(p) = plan.as_mut() {
            map_undo(cx, p);
        }
    }
    r.map(|()| (None, None)).map_err(|s| (s, None, None))
}

/// `process_replace_call` after its tables: the begin, the clearing steps and the end, or the abort. A frame of its own (KT13).
#[inline(never)]
fn replace_run(cx: &mut super::call::CallCx, a: [u64; 6]) -> Result<(), Status> {
    let mut call = replace_section(cx, Some(&a), 0, |c| ksys::process_replace_begin(c, a))?;
    let r = loop {
        match replace_section(cx, None, call.tpid, |c| {
            ksys::process_replace_step(c, &mut call)
        }) {
            Ok(true) => {}
            Ok(false) => {
                irq::window(); // (the switch point between two batches)
                continue;
            }
            Err(e) => break Err(e),
        }
        match replace_section(cx, Some(&a), call.tpid, |c| {
            Ok(ksys::process_replace_end(c, &a, &call))
        }) {
            Ok(Some(r)) => break r,
            Ok(None) => irq::window(), // (a page came back: clear again)
            Err(e) => break Err(e),
        }
    };
    if r.is_err() {
        // (the old regions as they were; a target that ended is its teardown's)
        let _ = replace_section(cx, None, call.tpid, |c| {
            ksys::process_replace_abort(c, &call);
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
fn map_attempt(cx: &mut super::call::CallCx, n: usize, a: [u64; 6]) -> Attempt {
    match map_plan(cx, n, a) {
        Ok(Some((mut plan, a2))) => map_planned(cx, n, &mut plan, a2),
        Ok(None) => Attempt::Small,
        Err(e) => Attempt::Done(bad(e)),
    }
}

/// `map_attempt` once planned: the slices, then the mapping. A frame of its own (KT13).
#[inline(never)]
fn map_planned(
    cx: &mut super::call::CallCx,
    n: usize,
    plan: &mut ksys::TablePlan,
    a2: [u64; 6],
) -> Attempt {
    if let Err(e) = map_build(cx, plan) {
        map_undo(cx, plan);
        return Attempt::Done(bad(e));
    }
    let mut walk = None;
    let made = map_final(cx, (n, a2), plan, &mut walk);
    // (a SNAPSHOT clone's write-protect of its source's mappings, a space at a time, before the call answers: COW1, T335 C)
    if let Some(sc) = walk {
        snapshot_run(sc);
    }
    map_finish(cx, plan, made)
}

/// Every slice of `plan`'s tables, each a section of its own (the target's space alone) with the switch point between. A frame of its own (KT13).
#[inline(never)]
fn map_build(cx: &mut super::call::CallCx, plan: &mut ksys::TablePlan) -> Result<(), Status> {
    loop {
        let tpid = plan.tpid;
        if call_section(cx, (false, Sp::One(tpid)), |c| ksys::tables_step(c, plan))? {
            return Ok(());
        }
        irq::window();
    }
}

/// What the final section said, and the slices given back when the call failed or went stale. A frame of its own (KT13).
#[inline(never)]
fn map_finish(
    cx: &mut super::call::CallCx,
    plan: &mut ksys::TablePlan,
    made: Option<Reply>,
) -> Attempt {
    match made {
        Some(Ok((first, second))) => Attempt::Done(Ok((plan.placed.or(first), second))),
        Some(Err(x)) if plan.placed.is_some() && x.0 == Status::InvalidArgs => {
            // (the place is taken by a sibling since: place again)
            map_undo(cx, plan);
            Attempt::Again
        }
        Some(Err(x)) => {
            map_undo(cx, plan);
            Attempt::Done(Err(x))
        }
        None => {
            map_undo(cx, plan);
            Attempt::Again
        }
    }
}

/// How many times a large mapping is started again after what it built went stale (see `process_map_call`).
const MAP_ATTEMPTS: u32 = 8;

/// `process_map_call`'s first part: the plan, and the arguments the final call is made with (an ANYWHERE mapping names its place). The handles resolved first
/// (the target's space, or a clone's source and target, T335), with no lock (OMM3). (The negative control `fault-omm3-resolve-locked` runs this section under
/// the object lock: `memory_calls_take_no_obj0` must then fail on `PROCESS_MAP`.)
#[inline(never)]
fn map_plan(
    cx: &mut super::call::CallCx,
    n: usize,
    a: [u64; 6],
) -> Result<Option<(ksys::TablePlan, [u64; 6])>, Status> {
    let plan = |cx: &mut super::call::CallCx| {
        call_section(cx, (false, Sp::Call(n, &a)), |c| {
            let mut a2 = a;
            Ok(ksys::tables_prepare(c, n, &mut a2)?.map(|p| (p, a2)))
        })
    };
    #[cfg(feature = "fault-omm3-resolve-locked")]
    return crate::bkl::section(|| plan(cx));
    #[cfg(not(feature = "fault-omm3-resolve-locked"))]
    plan(cx)
}

/// Give back every slice of `plan` (each a section of its own, the target's space alone, with the switch point between).
#[inline(never)]
fn map_undo(cx: &mut super::call::CallCx, plan: &mut ksys::TablePlan) {
    loop {
        let tpid = plan.tpid;
        if call_section(cx, (false, Sp::One(tpid)), |c| {
            ksys::tables_undo_step(c, plan)
        }) {
            return;
        }
        irq::window();
    }
}

/// The mapping itself, its tables built, in one section that resolves the handles again and holds the spaces they name (P2: `tables_current`'s generation check,
/// with the target's presence from the index and its end from its cell, no lock); `None` when the tables are no longer the ones it needs.
#[inline(never)]
fn map_final(
    cx: &mut super::call::CallCx,
    (n, a): (usize, [u64; 6]),
    plan: &ksys::TablePlan,
    walk: &mut Option<(u64, u64)>,
) -> Option<Reply> {
    call_section(cx, (false, Sp::Call(n, &a)), |c| {
        if !ksys::tables_current(c, n, &a, plan) {
            return None;
        }
        let r = ksys::proc_call_prebuilt(n, a, c).unwrap_or_else(|| bad(Status::BadSyscall));
        // (the walker, this thread, was set in the hold that put the fence up: `Vmos::snapshot_fence`, OMM2)
        *walk = c.machine.take_snapshot();
        Some(r)
    })
}

/// `process_unmap` (T207 PR 3b): the regions are marked dying under the locks of the call (every failure is there), then the mappings go a batch at a
/// time, each batch under the target's address-space lock and the memory locks with a shootdown before they are let go, and the switch point between
/// two batches. A sibling that touches the range meanwhile takes an exception (a dying region is no region). No section takes `OBJ0` (OMM3); a step finds the
/// target's end in its cell (P3), and a caller that was killed stops the steps (the end still runs).
#[inline(never)] // (KT13: its batch of frames must not sit in the frame of a caller on every call's path)
fn process_unmap_call(cx: &mut super::call::CallCx, a: [u64; 6]) -> Reply {
    // the first part: the handle resolved first, then the target's space alone (T335)
    let call = match call_section(cx, (false, Sp::Call(nr::PROCESS_UNMAP, &a)), |c| {
        ksys::process_unmap_begin(c, a)
    }) {
        Ok(c) => c,
        Err(e) => return bad(e),
    };
    let cursor = core::cell::Cell::new(call.start);
    let part = |cx: &mut super::call::CallCx, end: bool| -> Result<bool, Status> {
        if !end && caller_killed(cx) {
            return Err(Status::BadState);
        }
        call_section(cx, (false, Sp::One(call.tpid)), |c| {
            if end {
                // (the tables go a slice at a time too: `ksys::TABLE_CHUNK_PAGES` of address space, and the switch point between two slices)
                let mut at = cursor.get();
                let done = ksys::process_unmap_end_step(c, call, &mut at);
                cursor.set(at);
                Ok(done)
            } else {
                ksys::process_unmap_step(c, call)
            }
        })
    };
    let mut r = part(cx, false);
    while r == Ok(false) {
        irq::window();
        r = part(cx, false);
    }
    // (the end runs on every path: what the unmap did not finish is given back, and a target that is gone has nothing to give: T297)
    while part(cx, true) == Ok(false) {
        irq::window();
    }
    match r {
        Ok(_) => Ok((None, None)),
        Err(e) => bad(e),
    }
}

/// `process_protect` (T207 PR 3b): the regions take their new permissions under the locks of the call (every failure is there), then the page-table
/// entries follow a batch at a time under the target's address-space lock, with the switch point between batches; the shootdown and the
/// instruction-cache sync come before the call returns (M9). No section takes `OBJ0` (OMM3); a step finds the target's end in its cell (P3), and a caller that
/// was killed stops the steps (the end still runs).
#[inline(never)] // (KT13: its batch of frames must not sit in the frame of a caller on every call's path)
fn process_protect_call(cx: &mut super::call::CallCx, n: usize, a: [u64; 6]) -> Reply {
    // (the handle resolved first, then the target's space alone: T335)
    let mut call = match call_section(cx, (false, Sp::Call(nr::PROCESS_PROTECT, &a)), |c| {
        ksys::process_protect_begin(c, a)
    }) {
        Ok(c) => c,
        Err(e) => return bad(e),
    };
    let part = |cx: &mut super::call::CallCx,
                call: &mut ksys::ProtectCall,
                end: bool|
     -> Result<bool, Status> {
        if !end && caller_killed(cx) {
            return Err(Status::BadState);
        }
        let tpid = call.tpid;
        call_section(cx, (false, Sp::One(tpid)), |c| {
            if end {
                ksys::process_protect_end(c, n, *call);
                Ok(true)
            } else {
                ksys::process_protect_step(c, n, call)
            }
        })
    };
    let mut r = part(cx, &mut call, false);
    while r == Ok(false) {
        irq::window();
        r = part(cx, &mut call, false);
    }
    // (what was changed before a refusal still reaches every instruction fetch: M9)
    let _ = part(cx, &mut call, true);
    match r {
        Ok(_) => Ok((None, None)),
        Err(e) => bad(e),
    }
}

/// The memory calls of one section (OMM3: `vmo_create_child`, `process_sync_icache`, `resource_swap`, and a small `process_map` or `process_clone_region`, ORG4's
/// `Attempt::Small`), with no `OBJ0`: the caller's `HT` for `vmo_create_child` (its full-path object and publish write the table) and `resource_swap` (its paying job's handle looked up and charged in one hold), the spaces the handles name, the
/// memory session, then `ksys::mem_call`; a SNAPSHOT's write-protect of its source's mappings is a walk after the section, a space at a time (COW1, T335 C).
#[inline(never)] // (a frame of its own, not folded into `process_call`: KT13, T172)
fn mem_table_call(cx: &mut super::call::CallCx, n: usize, a: [u64; 6]) -> Reply {
    // (`resource_swap` holds it too: the paying job's handle is looked up and charged in one hold, so no close of it frees the job between, OMM3)
    let inserts = matches!(n, nr::VMO_CREATE_CHILD | nr::RESOURCE_SWAP);
    let mut walk = None;
    let r = call_section(cx, (inserts, Sp::Call(n, &a)), |c| {
        let r = ksys::mem_call(n, a, c).unwrap_or_else(|| bad(Status::BadSyscall));
        walk = c.machine.take_snapshot();
        r
    });
    if let Some(sc) = walk {
        snapshot_run(sc);
    }
    r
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
    locked_state(|s| process_table_locked(s, n, a))
}

/// `process_table_call` under the object lock: the CPU times it may report, the address spaces it needs, then the call.
#[inline(never)]
fn process_table_locked(s: &mut UserState, n: usize, a: [u64; 6]) -> Reply {
    let me = caller_pid(s).map_err(|e| (e, None, None))?;
    let _ht = super::htlocks::TableLocks::of_call(s, me, n, &a); // (`HT` before `AS` and the memory locks; a clone's source and target)
    table_call_machine(s, me, n, a)
}

/// The call with its machine (a frame of its own, KT13: the table locks of the caller are held by the frame above).
#[inline(never)]
fn table_call_machine(s: &mut UserState, me: u64, n: usize, a: [u64; 6]) -> Reply {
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
    // (the handles resolved first, then the spaces they name, before the memory locks: none, or the caller's)
    let mut held = AsLocks::of_call(s, me, n, &a);
    proc_call_in(s, (me, &mut held), machine, n, a)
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
        objs: kcore::ipc::Kobjs::new(&s.reg, &mut s.sec),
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

/// After a call, and before a thread blocks or ends: what the thread owes before it runs on. The copies it logged are synced by it (COW1,
/// T335 slice E, OD285: `copy_sync`); one look at its own record when it owes nothing. The points between its sections are preemption points
/// (`irq::window`): a page fault's path runs [`cow_sync_fault`].
pub(crate) fn cow_sync() {
    // (X7, OMM3: a wait on a page fault's path, a pager's or a fence's, syncs with switch points: no preemption window on the fault's frame)
    if on_fault_path() {
        cow_sync_with(Between::Switch);
    } else {
        cow_sync_with(Between::Window);
    }
}

/// Is the calling thread on a page fault's path (its own flag, set by the trap's fault branch: `fault_path`)?
pub(crate) fn on_fault_path() -> bool {
    thread::own_part().is_some_and(|p| p.in_fault.load(core::sync::atomic::Ordering::Relaxed))
}

/// A point between two slices of work with nothing held: a preemption point (`irq::window`), or on a page fault's path a switch point (X7, OMM3).
pub(crate) fn slice_point() {
    if on_fault_path() {
        switch_point();
    } else {
        irq::window();
    }
}

/// The calling thread enters (`true`) or leaves its page fault's path (OMM3, X7).
pub(crate) fn fault_path(on: bool) {
    if let Some(p) = thread::own_part() {
        p.in_fault.store(on, core::sync::atomic::Ordering::Relaxed);
    }
}

/// `cow_sync` on a page fault's path (OMM3, M31, M42: the quiet fault's tail and the full fault's): with no lock held, and the points between its sections switch
/// points (X7: a page fault's path takes no window).
pub(crate) fn cow_sync_fault() {
    cow_sync_with(Between::Switch);
}

/// `cow_sync` with `between` between two sections (a call's tail: a preemption point; a fault's: a switch point).
fn cow_sync_with(between: Between) {
    if kcore::aspace::DRAIN_PENDING.load(core::sync::atomic::Ordering::Acquire)
        || crate::percpu::owed(|_, o| o.drain_owed())
    {
        // (LA1: the pages of VMOs that other calls closed: deferred work of others, counted under its own path with the drain and the notices below)
        let was = crate::census::enter_off(crate::census::path::CALL_TAIL_DRAIN);
        drain_dying_with(between);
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
    copy_sync(between);
}

/// Write the dirty notices that are owed (T317, `ksys::pager::pager_send_notices`). A frame of its own (KT13).
#[inline(never)]
fn send_notices() {
    // (OMM1: each notice's end read under its pager's `OBJ` and written with no lock above the pair's: no `OBJ0`. Interrupts off, as `any_state`'s section
    // had them: `cow_sync` runs this from a thread killed before it ran (`lifecycle::leave`) and from `thread::block`, with them on, and the write's
    // epoch read section asserts them off; review of the smoke 48891454581 fix)
    irq::off(|| {
        if let Some(mut env) = super::pagers::KernelEnv::new() {
            let mut mem = crate::vmofam::Session::call();
            ksys::pager::pager_send_notices(&mut env, &mut mem);
        }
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
    if on_fault_path() {
        drain_dying_with(Between::Switch);
    } else {
        drain_dying_with(Between::Window);
    }
}

/// `drain_dying` with `between` between two steps (a page fault's path: a switch point, X7).
fn drain_dying_with(between: Between) {
    let mine = crate::percpu::owed(|_, o| o.take_drain());
    loop {
        let was = irq::save_and_disable();
        let more = crate::vmofam::drain_step(kcore::aspace::RANGE_STEP);
        irq::restore(was);
        if !more {
            return;
        }
        // (a caller that holds the BKL, or a bystander on a page fault's path (OMM3: no interrupt is taken there, so other calls' drain would run whole with
        // interrupts off), takes one step and leaves the rest for the next call's tail, which finds DRAIN_PENDING still set, and gets its wait back only if it had one)
        // (on a page fault's path only a bystander stops after one step: a thread that owes the drain itself, a VMO it left dying, drains to the end with switch
        // points, so it is not back in user mode with that VMO still draining)
        if crate::bkl::holds() || (between == Between::Switch && !mine) {
            crate::percpu::owed(|_, o| o.put_back_drain(mine));
            return;
        }
        between.point();
    }
}

/// The running thread's copy sync (T335 section 3 (5), slice E, OD285): its own space's translations a copy-on-write fault replaced are dropped on every
/// hart that ran the space (MM8), then, for each family it logged into (`kcore::cowsync::Owed`), each entry **it** logged is taken under the family's
/// lock alone and walked over the node's mappings and every node's below it (`MapperWalk`, node-major, the bound read in the hold that took the entry),
/// one space at a time: the owner's `AS` alone, then the family's, its translations of that node cleared and its harts shot down before the locks go
/// (TLB2), with a point between sections (`copy_sync_point`: `between`'s, or with the big lock held the lock's release and a switch point). No other thread takes
/// these entries, so when this returns nothing the thread logged is shown stale anywhere, and it may run on. Never more than one `AS` at a time; none is held by
/// the caller. A frame of its own (KT13).
#[inline(never)]
fn copy_sync(between: Between) {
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
            match mem_section(true, |m| {
                ksys::walks::copy_next_in(m, (fam, me), &mut cursor, &mut w)
            }) {
                ksys::walks::CopyNext::Begun => {}
                // (the look's budget is spent, KW1: the same point as between two sections of a walk)
                ksys::walks::CopyNext::More => {
                    copy_sync_point(between);
                    continue;
                }
                ksys::walks::CopyNext::None => break,
            }
            loop {
                match mem_section(true, |m| ksys::walks::walk_next_in(m, &mut w)) {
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
                copy_sync_point(between);
            }
            // (the walk's end: its family no longer holds takeovers off for it, OD285 (10))
            mem_section(true, |m| ksys::walks::walk_end_in(m, &w));
        }
    }
}

/// The stranger look (`kcore::aspace::Vmos::strangers_check`) a killed thread's call kept in the family of VMO `vmo` is not going to be asked for again:
/// it goes (ASF1, OD292), in a memory-only section (OMM3: no `OBJ0`). A frame of its own (KT13).
#[inline(never)]
pub(super) fn look_abandon(vmo: u64, look: u64) {
    mem_section(true, |m| m.mem.fam(vmo).vmos.strangers_abandon(look));
}

/// The point between two sections of the copy sync (KW1, ASF1, OD290), its caller's (M37, M40, OMM3): in a call's tail a preemption point (`irq::window`); on a
/// **page fault's path** a switch point with no lock held (`Between::Switch`: X7 keeps a window off it). Where the caller holds the big lock (the waits of
/// `thread.rs` that sync before they look at their own state, `wait_deadline_registered`: LA6's), the lock is let go and a switch point is passed, then the lock
/// is taken again. So no stretch of the sync under any lock is longer than one section, whatever the number of spaces that map what the thread copied.
#[inline(never)]
fn copy_sync_point(between: Between) {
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
        between.point();
    }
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
        wake = collector::refused_in_section(nr::PROCESS_CREATE, status_of(&r));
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
    let (_ht, _kt) = start_tables(s, me, &a); // (the caller's and the target's: the bootstrap handle moves between them; the kernel's, for the first thread's exception room)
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
            &mut kcore::ipc::Kobjs::new(&s.reg, &mut s.sec),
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
        wake = collector::refused_in_section(nr::THREAD_SPAWN, status);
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

/// The tables of a `thread_spawn`: the caller's, and the kernel's when the target process is covered by an exception channel (a frame of its own: KT13).
#[inline(never)]
fn spawn_tables(
    s: &UserState,
    me: u64,
    a: &[u64; 6],
) -> (super::htlocks::TableLocks, super::htlocks::KernelHold) {
    let target = ksys::spawn_target(&s.reg, &s.procs, me, a[0]).unwrap_or(me);
    (
        super::htlocks::TableLocks::one(s, me),
        super::htlocks::KernelHold::if_covered(s, target),
    )
}

/// The tables of a `process_start`: the caller's and the target's, and the kernel's when the target is covered (a frame of its own: KT13).
#[inline(never)]
fn start_tables(
    s: &UserState,
    me: u64,
    a: &[u64; 6],
) -> (super::htlocks::TableLocks, super::htlocks::KernelHold) {
    let target = ksys::start_target(&s.reg, &s.procs, me, a[0]).unwrap_or(me);
    (
        super::htlocks::TableLocks::of_call(s, me, nr::PROCESS_START, a),
        super::htlocks::KernelHold::if_covered(s, target),
    )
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
    let (_ht, _kt) = spawn_tables(s, me, &a); // (the thread's handle goes into the caller's table, and its exception room's into the kernel's, made under the address space's section; `HT` before `AS`)
                                              // (the kernel stack first: NO_MEMORY with nothing changed, before any other error, as it was; then the record, copied in from the caller's memory
                                              // holding the caller's space alone; then the handle resolved and the target's space alone: T335)
    let prepared = thread::prepare_user_thread().ok_or(Status::NoMemory)?;
    let rec = spawn_record_in(s, me, a)?;
    spawn_in_target(s, (me, creator, a), &rec, prepared, pin)
}

/// `thread_spawn_steps`' last part: the target's address space alone, then the spawn (a frame of its own: KT13).
#[inline(never)]
fn spawn_in_target(
    s: &mut UserState,
    (me, creator, a): (u64, kcore::sched::Prio, [u64; 6]),
    rec: &ksys::SpawnRecord,
    prepared: thread::PreparedThread,
    pin: Option<usize>,
) -> Result<(u64, Tid), Status> {
    let mut held = match ksys::spawn_target(&s.reg, &s.procs, me, a[0]) {
        Some(t) => AsLocks::one(s, t),
        // (the call refuses the handle with the same lookup, before it reaches a space)
        None => AsLocks::none(),
    };
    spawn_and_register(s, (me, creator, a), (&mut held, rec), prepared, pin)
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

/// The job of user thread `tid`, from the state the caller holds (`fp::write_fp` charges the register state to it and must not open the state again).
fn job_of(s: &UserState, tid: kcore::sched::Tid) -> Option<kcore::job::JobId> {
    let pid = s.pid_of(tid)?;
    Some(s.procs.get(&pid)?.job)
}

/// The caller of a pager or swap call as `ksys::pager` reads it (OMM3): the registry, the caller's table (looked up with no lock) and the other processes' headers.
fn pager_caller<'a>(
    objs: &'a ipc::Kobjs<'_>,
    handles: Option<&'a klock::htcell::HtCell>,
) -> Result<ksys::pager::Caller<'a>, Status> {
    Ok(ksys::pager::Caller {
        reg: objs.registry_for_call(),
        handles: handles.ok_or(Status::BadState)?,
        procs: &super::Index,
    })
}

/// `pager_create() -> (pager, channel)` (MM9), with no `OBJ0` (OMM3): the caller's `HT` for the call (its two inserts, and the pager listed under its job before
/// another thread of the process can close the new handles), the request channel's kernel end into the kernel's own table (its `HT`, the last instance), the
/// pager's object made the hot way.
#[inline(never)] // (a frame of its own, not folded into `process_call`: KT13, T172)
pub(super) fn pager_create_call(cx: &mut super::call::CallCx, a: [u64; 6]) -> Reply {
    let was = irq::save_and_disable();
    let r = {
        let (mut objs, caller) = cx.split();
        let _ht = super::htlocks::TableLocks::of_cell(caller.handles); // (before the ledger's gate)
        ksys::pager::pager_create_in(
            &mut objs,
            (caller.handles, caller.job),
            super::ktable(),
            &mut kmem::lazy_jobs(),
            a,
        )
    };
    irq::restore(was);
    let (p, c) = r.map_err(|e| (e, None, None))?;
    Ok((Some(p), Some(c)))
}

/// `pager_supply(pager, vmo, offset, length, source, source_offset)` (MM9). A partly done supply still ends the waits of the pages it moved.
///
/// Three parts (T335 C, `ksys::walks`): the first section checks everything and marks the source (from here a fault on it waits, and a call that would
/// change it waits for the supply, lending, and is made again: OD284); the walk takes the source's pages out of every space that maps them, a space at a time with a switch point between; the
/// last section moves the frames and takes the mark down, whatever became of the caller meanwhile. No part takes `OBJ0` (OMM3).
#[inline(never)] // (a frame of its own, not folded into `process_call`: KT13, T172)
pub(super) fn pager_supply_call(cx: &mut super::call::CallCx, a: [u64; 6]) -> Reply {
    let mut call = ksys::pager::SupplyCall::EMPTY;
    // (the walker, this thread, is set in the hold that marks the source: `Vmos::supply_hold`, OMM2; a thread its fence holds off lends to this one, OD284)
    let begun = call_section(cx, (false, Sp::None), |c| {
        let ksys::CallCtx {
            objs, handles, mem, ..
        } = c;
        let caller = pager_caller(objs, *handles)?;
        ksys::pager::pager_supply_begin(caller, &mut **mem, a, &mut call)
    });
    if let Err(e) = begun {
        return bad(e);
    }
    walk_run(call.walk);
    let (ending, r) = mem_section(false, |m| {
        ksys::pager::pager_supply_finish(&mut *m.mem, &call)
    });
    // (P7, OMM1: the frames moved in the family's sections; **then** the waits for them end, under the pager's `OBJ` alone)
    if let Some(mut env) = super::pagers::KernelEnv::new() {
        ksys::pager::end_waits(&mut env, &ending);
    }
    // (the source's mark is down: the threads it held off are woken, and their lends to this thread go)
    super::fence::ended(&[call.source()]);
    match r {
        Ok(()) => Ok((None, None)),
        Err(e) => bad(e),
    }
}

/// `pager_query_dirty(pager, vmo, offset, length, buffer, entries) -> (actual, avail)` (T317), with no `OBJ0` (OMM3, M17): the caller's own space, the runs
/// written into a kernel buffer reserved before the family's section and copied to the caller after it (`ksys::pager::pager_query_dirty_in`).
#[inline(never)] // (a frame of its own, not folded into `process_call`: KT13, T172)
pub(super) fn pager_query_dirty_call(cx: &mut super::call::CallCx, a: [u64; 6]) -> Reply {
    let me = cx.pid;
    let (actual, avail) = call_section(cx, (false, Sp::One(me)), |c| {
        let ksys::CallCtx {
            objs,
            handles,
            mem,
            spaces,
            ..
        } = c;
        // (the caller's own space: the buffer is written, and a copy that faults is the caller's)
        if !spaces.holds(me) {
            return Err(Status::BadState);
        }
        let caller = pager_caller(objs, *handles)?;
        ksys::pager::pager_query_dirty_in(caller, &mut **spaces, &mut **mem, a)
    })
    .map_err(|e| (e, None, None))?;
    Ok((Some(actual), Some(avail)))
}

/// `pager_writeback_begin(pager, vmo, offset, length) -> pages` (T317): the write permission goes off every mapping of the pages, and the harts that ran
/// them drop their translations, before the call answers. The first section puts the pages in transit and marks the VMO; the walk takes the write
/// permission away a space at a time, with a switch point between (T335 C, `ksys::walks`); its end takes the mark down. No part takes `OBJ0` (OMM3).
#[inline(never)] // (a frame of its own, not folded into `process_call`: KT13, T172)
pub(super) fn pager_writeback_begin_call(cx: &mut super::call::CallCx, a: [u64; 6]) -> Reply {
    let mut w = ksys::VmoWalk::EMPTY;
    // (the walker, this thread, is set in the hold that marks the VMO: `Vmos::protect_begin`, OMM2; a call the walk refuses meanwhile lends to this
    // thread and waits, OD284)
    let started = call_section(cx, (false, Sp::None), |c| {
        let ksys::CallCtx {
            objs, handles, mem, ..
        } = c;
        let caller = pager_caller(objs, *handles)?;
        ksys::pager::pager_writeback_start(caller, &mut **mem, a, &mut w)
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

/// `pager_writeback_done(pager, vmo, offset, length) -> pages` (T317), with no `OBJ0` (OMM3).
#[inline(never)] // (a frame of its own, not folded into `process_call`: KT13, T172)
pub(super) fn pager_writeback_done_call(cx: &mut super::call::CallCx, a: [u64; 6]) -> Reply {
    let n = call_section(cx, (false, Sp::None), |c| {
        let ksys::CallCtx {
            objs, handles, mem, ..
        } = c;
        let caller = pager_caller(objs, *handles)?;
        ksys::pager::pager_writeback_done_in(caller, &mut **mem, a)
    })
    .map_err(|e| (e, None, None))?;
    Ok((Some(n), None))
}

/// `pager_fail(pager, vmo, offset, length, status)` (MM9), with no `OBJ0` (OMM3).
#[inline(never)] // (a frame of its own, not folded into `process_call`: KT13, T172)
pub(super) fn pager_fail_call(cx: &mut super::call::CallCx, a: [u64; 6]) -> Reply {
    let e = call_section(cx, (false, Sp::None), |c| {
        let ksys::CallCtx {
            objs, handles, mem, ..
        } = c;
        let caller = pager_caller(objs, *handles)?;
        ksys::pager::pager_fail_check(caller, &mut **mem, a)
    })
    .map_err(|e| (e, None, None))?;
    // (OMM1: the waits end under the pager's `OBJ` alone, after the call's section)
    if let Some(mut env) = super::pagers::KernelEnv::new() {
        ksys::pager::end_waits(&mut env, &e);
    }
    Ok((None, None))
}

/// `swap_attach(swap, pager, window, window_pages, slots, scope)` (T324, OD254): register a pager as a swap area. Every family is marked due for the swap-out
/// sweep afterwards (the pages it already has are candidates now). No part takes `OBJ0` (OMM3).
#[inline(never)] // (a frame of its own, not folded into `process_call`: KT13, T172)
pub(super) fn swap_attach_call(cx: &mut super::call::CallCx, a: [u64; 6]) -> Reply {
    // (the caller's `HT` held from the handles' lookup to the area's making (OMM3): no thread of the caller closes the scope job's handle or the window's
    // meanwhile, so the job the area is scoped to and the window VMO are the ones the handles named, not a later job in the same slot)
    call_section(cx, (true, Sp::None), |c| {
        let ksys::CallCtx {
            objs, handles, mem, ..
        } = c;
        let caller = pager_caller(objs, *handles)?;
        let at = ksys::swap::swap_attach_check(caller, &mut **mem, a)?;
        mem.end();
        // (OMM1: the area is made in its pager's body under its `OBJ` (after `HT` in the order))
        super::pagers::swap_attach_finish(at)
    })
    .map_err(|e| (e, None, None))?;
    crate::vmofam::swap_mark_all_due();
    Ok((None, None))
}

/// `swap_done(pager, index, status)` (T324, OD254): the swap pager's answer to a request. The threads it ends the waits of are woken. The handle is looked up with
/// no lock and no section (OMM3).
#[inline(never)] // (a frame of its own, not folded into `process_call`: KT13, T172)
pub(super) fn swap_done_call(cx: &mut super::call::CallCx, a: [u64; 6]) -> Reply {
    let checked = {
        let (objs, caller) = cx.split();
        pager_caller(&objs, Some(caller.handles))
            .and_then(|caller| ksys::swap::swap_done_check(caller, a))
    };
    let (pager, idx, status) = checked.map_err(|e| (e, None, None))?;
    // (OMM1: the answer under the area's `OBJ` (the page's family under it), the waits ended and the area flushed after it; no `OBJ0`)
    super::pagers::swap_answer(pager, idx, status).map_err(|e| (e, None, None))?;
    Ok((None, None))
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
