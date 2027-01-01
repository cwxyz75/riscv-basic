//! The process, thread and job syscalls that need the scheduler (what the pure half in `ksys` decides, the kernel carries out).

use super::*;
use falloc::Reserved;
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
    process_call_more(n, a)
}

/// The memory calls of `process_call` (OMM3: they run with **no `OBJ0`**, over the call's context `cx`, which `trap::dispatch_call` passes them: `trap::mem_route`
/// says which). A frame of its own (KT13).
#[inline(never)]
fn mem_process_call(cx: &mut super::call::CallCx, n: usize, a: [u64; 6]) -> Reply {
    match n {
        nr::RESOURCE_SWAP | nr::PROCESS_SYNC_ICACHE | nr::VMO_CREATE_CHILD | nr::FILE_COPY => {
            mem_table_call(cx, n, a)
        }
        nr::PROCESS_MAP | nr::PROCESS_CLONE_REGION => process_map_call(cx, n, a),
        nr::PROCESS_MAP_INFO => map_info_call(cx, a),
        nr::PROCESS_UNMAP => process_unmap_call(cx, a),
        nr::PROCESS_PROTECT => process_protect_call(cx, n, a),
        nr::VMO_DECOMMIT | nr::VMO_SET_SIZE => vmo_range_call(cx, n, a),
        nr::VMO_SEAL => vmo_seal_call(cx, a),
        _ => mem_pager_call(cx, n, a),
    }
}

/// `mem_process_call`'s pager and swap calls (a frame of its own: KT13).
#[inline(never)]
fn mem_pager_call(cx: &mut super::call::CallCx, n: usize, a: [u64; 6]) -> Reply {
    match n {
        nr::PAGER_CREATE => pager_create_call(cx, a),
        nr::PAGER_SUPPLY => pager_supply_call(cx, a),
        nr::PAGER_FAIL => pager_fail_call(cx, a, 0),
        nr::PAGER_FAIL_GRANT => pager_fail_call(cx, a, abi::pager::GRANT),
        nr::PAGER_ATTACH_GRANTS | nr::PAGER_REVOKE => pager_grant_word_call(cx, n, a),
        nr::PAGER_GRANT => pager_grant_call(cx, a),
        nr::SWAP_ATTACH => swap_attach_call(cx, a),
        nr::SWAP_DONE => swap_done_call(cx, a),
        nr::PAGER_QUERY_DIRTY => pager_query_dirty_call(cx, a),
        nr::PAGER_WRITEBACK_BEGIN => pager_writeback_begin_call(cx, a),
        nr::PAGER_WRITEBACK_DONE => pager_writeback_done_call(cx, a),
        nr::PAGER_WRITEBACK_FAIL => pager_writeback_fail_call(cx, a),
        _ => bad(Status::BadSyscall),
    }
}

/// `process_call`'s second half (a frame of its own: each arm passes the arguments by value, and a frame holds one copy per arm, KT13).
#[inline(never)]
fn process_call_more(n: usize, a: [u64; 6]) -> Reply {
    match n {
        nr::PROCESS_KILL => process_kill(a),
        _ => process_call_rest(n, a),
    }
}

/// `process_call`'s thread-state calls.
#[inline(never)]
fn process_call_rest(n: usize, a: [u64; 6]) -> Reply {
    match n {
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
    /// (Not an `Option`: its tag would grow the record, which every call's frame holds, KT13, by the 8 bytes the slack's word added; `sched_live` is a flag beside the other two.)
    sched: (kcore::sched::Tid, ksys::SchedReading),
    sched_live: bool,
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
    Snapshot(kcore::aspace::VmoRef, kcore::aspace::VmoRef),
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

    /// The calling thread, which handle 0 names (OF6).
    pub(super) fn set_current(&mut self, tid: kcore::sched::Tid) {
        self.current_tid = tid;
    }

    /// Did `read_cpu` find no memory for its list?
    pub(super) fn no_memory(&self) -> bool {
        self.no_memory
    }

    /// The thread's display name the call read or gave, if any.
    pub(super) fn label(&self) -> Option<(kcore::sched::Tid, kcore::name::DisplayName)> {
        match self.after {
            After::Label(t, n) => Some((t, n)),
            _ => None,
        }
    }

    /// The SNAPSHOT whose walk the call's section left (taken).
    fn take_snapshot(&mut self) -> Option<(kcore::aspace::VmoRef, kcore::aspace::VmoRef)> {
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
    pub(super) fn read_cpu(&mut self, s: &ksys::Shared, me: u64, a: [u64; 6]) {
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
                (self.sched, self.sched_live) =
                    sched_of(s, tid).map_or_else(Default::default, |r| ((tid, r), true));
            }
            abi::info::THREAD => self.read_thread(s, &caller.handles, h),
            abi::info::PROCESS => self.read_process(s, &caller.handles, h),
            _ => {}
        }
    }

    /// `read_cpu` for a thread handle: its CPU time and scheduling state, if it lives. A frame of its own (KT13).
    #[inline(never)]
    fn read_thread(&mut self, s: &ksys::Shared, handles: &dyn kcore::hview::Lookup, h: Handle) {
        let Ok((obj, pid, ..)) = ipc::thread_cpu_info(&s.reg, handles, h, Rights::INSPECT) else {
            return;
        };
        let tid = ipc::thread_object_tid(&s.reg, obj);
        if tid.is_some() && !self.room(1) {
            return;
        }
        // (the figure is read in the hold of `PROC` that finds the thread live: its final one is stored in the hold that takes it out, so no later read
        // is lower, HR2)
        let tid = tid.filter(|t| {
            s.procs.get(&pid).is_some_and(|p| {
                let g = p.lock();
                let live = g.live_tids.contains(t);
                if live {
                    self.cpu.try_push((*t, thread::cpu_ns(*t))).reserved();
                }
                live
            })
        });
        if let Some(t) = tid {
            (self.sched, self.sched_live) =
                sched_of(s, t).map_or_else(Default::default, |r| ((t, r), true));
        }
    }

    /// `read_cpu` for the NAME topic on a handle: the display name of the thread it names, if it names a live one. A frame of its own (KT13).
    #[inline(never)]
    fn read_thread_label(
        &mut self,
        s: &ksys::Shared,
        handles: &dyn kcore::hview::Lookup,
        h: Handle,
    ) {
        let Ok((obj, pid, ..)) = ipc::thread_cpu_info(&s.reg, handles, h, Rights::INSPECT) else {
            return;
        };
        let tid = ipc::thread_object_tid(&s.reg, obj).filter(|t| {
            s.procs
                .get(&pid)
                .is_some_and(|p| p.lock().live_tids.contains(t))
        });
        if let Some(t) = tid {
            if let Some(n) = thread::user_name(t) {
                self.after = After::Label(t, n);
            }
        }
    }

    /// `read_cpu` for a process handle: the CPU time of each of its live threads. A frame of its own (KT13).
    #[inline(never)]
    fn read_process(&mut self, s: &ksys::Shared, handles: &dyn kcore::hview::Lookup, h: Handle) {
        let Ok((pid, ..)) = ipc::process_cpu_info(&s.reg, handles, h, Rights::INSPECT) else {
            return;
        };
        if let Some(p) = s.procs.get(&pid) {
            // (the room before the process's lock, from its count; a thread made between the count and the walk is left out: a sum allowed to be torn)
            if !self.room(p.threads_alive()) {
                return;
            }
            let g = p.lock();
            for &t in g.live_tids.iter().take(p.threads_alive()) {
                if !self.room(1) {
                    return;
                }
                self.cpu.try_push((t, thread::cpu_ns(t))).reserved();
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

/// A live thread's base and effective priority and its flags (the THREAD topic, AC5), read before the memory locks, as
/// the THREAD topic read them; `None` for a thread the scheduler has forgotten.
fn sched_of(s: &ksys::Shared, tid: kcore::sched::Tid) -> Option<ksys::SchedReading> {
    let base = thread::priority_of(tid)?;
    Some(ksys::SchedReading {
        base,
        effective: thread::effective_priority_of(tid).unwrap_or(base),
        flags: s
            .with_part(tid, |p| {
                p.sched_flags.load(core::sync::atomic::Ordering::Relaxed)
            })
            .unwrap_or(0),
        timer_slack: thread::timer_slack_of(tid).unwrap_or(0),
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
    fn held_off(&mut self, pid: u64, token: u32) {
        // (NR5: the calling thread's own record, as a pager's page is: `trap::need_restart` takes it after the call)
        crate::vmofam::put_need(kcore::aspace::PagerNeed::space_op(pid, token));
    }
    fn plans_in_call(&self) -> bool {
        false
    }
    fn drop_check_need(&mut self) {
        let _ = crate::vmofam::take_need();
    }
    fn tables_stale(&mut self) {
        // (NR9: the mark for the call's own rounds, in the thread's record as every need is; `take_tables_stale` takes it before the call returns)
        crate::vmofam::put_need(kcore::aspace::PagerNeed::stale());
    }
    fn take_tables_stale(&mut self) -> bool {
        if !crate::vmofam::need_pending_mine() {
            return false;
        }
        match crate::vmofam::take_need() {
            Some(n) if matches!(n.kind(), kcore::aspace::NeedKind::Stale) => true,
            // (a need of the call's own: put back for the kernel's remake)
            Some(n) => {
                crate::vmofam::put_need(n);
                false
            }
            None => false,
        }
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
    // (OLF1: `object_get_info` runs under an object's lock and the caller's `AS`, which come after `PROC`: the two answers about a process's threads
    // are the ones `read_cpu` took before them)
    fn live_cpu_ns(&self, _p: &ksys::Process) -> u64 {
        self.cpu
            .iter()
            .fold(0u64, |s, (_, ns)| s.saturating_add(*ns))
    }
    fn thread_is_live(&self, _p: &ksys::Process, tid: kcore::sched::Tid) -> bool {
        let at = self.cpu.partition_point(|(t, _)| *t < tid);
        self.cpu.get(at).is_some_and(|(t, _)| *t == tid)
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
    fn defer_snapshot(
        &mut self,
        (source, child): (kcore::aspace::VmoRef, kcore::aspace::VmoRef),
    ) -> bool {
        self.after = After::Snapshot(source, child);
        true
    }
    fn thread_sched(&self, tid: kcore::sched::Tid) -> Option<ksys::SchedReading> {
        (self.sched_live && self.sched.0 == tid).then_some(self.sched.1)
    }
    fn harts_online(&self) -> u64 {
        crate::smp::online() as u64
    }
    fn ram_pages(&self) -> u64 {
        crate::kmem::machine().ram_pages()
    }
    fn commit_limit(&self) -> u64 {
        crate::kmem::machine().commit_limit()
    }
    fn commit_room(&self) -> u64 {
        crate::kmem::machine().commit_room()
    }
    fn job_subtree_cpu_ns(&self, job: kcore::job::JobId) -> u64 {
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
    // (NR5: the thread that runs the call, which an operation of the space names for those it holds off to lend their priority to)
    machine.current_tid = thread::current();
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
pub(super) fn mem_section<R>(
    local: bool,
    f: impl FnOnce(&mut ksys::MemCtx<'_, kmem::DirectMap>) -> R,
) -> R {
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
/// under the locks it needs and no lock between them (OMM3): the first resolves the handle and reads the target's space (its `AS` lock alone,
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
        cx.window(); // (the switch point: nothing is held)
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
/// in the table (`super::Index`: a process removed before is skipped, as the lookup skips it), the change and the shootdown of the harts
/// that ran the space before the locks go (TLB2). Interrupts are off for the whole section. Nothing else is read: the visit is the owner's space and the family's pages. A frame of its own (KT13).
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
/// leaves the batches before it done. The begin resolves the handle with no lock and reads the mapping processes' jobs from their
/// headers (P5); every later part is a memory-only section (P4).
#[inline(never)] // (KT13: its batch of frames must not sit in the frame of a caller on every call's path)
fn vmo_range_call(cx: &mut super::call::CallCx, n: usize, a: [u64; 6]) -> Reply {
    let call = match call_section(cx, (false, Sp::None), |c| ksys::vmo_range_begin(c, n, a)) {
        Ok(Some(c)) => c,
        Ok(None) => return Ok((None, None)),
        Err(e) => return bad(e),
    };
    let r = range_batches(n, call);
    // (the waits the end of the call ends may step a read request, which waits for a walk's fence)
    let _ = cx.park();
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
pub(super) fn range_batches(n: usize, call: ksys::RangeCall) -> Result<(), Status> {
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
    // A (the plan of the step's credit is made a slice at a time, a switch point between two: nothing is taken until it is made, and the frames are taken in the section
    // where it ended, VID4)
    while !mem_section(false, |m| ksys::vmo_range_take(m, call, batch))? {
        irq::window();
    }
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

/// STR3: a cut of a file a pager serves ends the waits for the pages it took **before** the hold is let go, whatever the batches came to: no growth and no new wait can be made while the
/// hold is up, so none of the waits it ends is for a page that is there to be supplied. The waiters look again and find the end for themselves. Whether it was a file's cut. A frame of its
/// own (KT13).
#[inline(never)]
fn end_cut_waits(call: ksys::RangeCall) -> bool {
    let early = mem_section(false, |m| {
        let f = m.mem.fam(call.id);
        if f.vmos.is_pager(call.id.id) {
            ksys::pager::pager_shrunk(&mut *m.mem, call.id)
        } else {
            None
        }
    });
    let done = early.is_some();
    if let (Some(e), Some(mut env)) = (early, super::pagers::KernelEnv::new()) {
        ksys::pager::end_waits(&mut env, &e);
    }
    if done {
        end_cut_grant_waits(call);
    }
    done
}

/// STR4: a cut of a trapped file also ends the waits for a grant of the pages from its new end up (they look again and find the end). A frame of its own (KT13).
#[inline(never)]
fn end_cut_grant_waits(call: ksys::RangeCall) {
    let grants = mem_section(false, |m| {
        ksys::pager::pager_shrunk_grants(&mut *m.mem, call.id)
    });
    if let (Some(e), Some(mut env)) = (grants, super::pagers::KernelEnv::new()) {
        ksys::pager::end_waits(&mut env, &e);
    }
}

/// The end of `vmo_range_call` (whether the call kept pages of a pager's VMO that were dirty): the VMO is no longer busy; for a shrink that ran to its end, the pages it took from a pager's VMO are not there to be
/// supplied, so the waits for them end (T317). A memory-only section (OMM3), then the waits under the pager's `OBJ` alone. A frame of its own (KT13).
#[inline(never)]
pub(super) fn range_finish_call(call: ksys::RangeCall, ok: bool) -> bool {
    let early_done = end_cut_waits(call);
    let (kept, ending) = mem_section(false, |m| {
        let f = m.mem.fam(call.id);
        let kept = f.vmos.range_end(f.mm, f.jobs, call.id.id, ok);
        let ending = if ok && !early_done {
            ksys::pager::pager_shrunk(&mut *m.mem, call.id)
        } else {
            None
        };
        (kept, ending)
    });
    // (NR2: the calls the VMO's hold kept off are woken, with no lock held, and lend nothing more to this thread: they make theirs again)
    super::fence::ended_range(&[call.id]);
    // (OMM1: the waits for the pages the shrink took end after the family's section, under the pager's `OBJ` alone)
    if let (Some(e), Some(mut env)) = (ending, super::pagers::KernelEnv::new()) {
        ksys::pager::end_waits(&mut env, &e);
    }
    // (AVR6, S8: a page out on swap whose slot the call took goes back to its area, and a thread waiting for it looks again: one load when none waits)
    if kcore::swap::waiting() != 0 {
        super::pagers::swap_slots_taken(call.id, (call.first, call.end));
    }
    kept
}

/// A walk over a VMO's mappings that a call's first section began (T335 C, `ksys::walks`: a SNAPSHOT's, a supply's, a writeback's), a space at a
/// time: the next space under the family's lock alone (a memory-only section, OMM3), then its visit holding that space's `AS` lock alone (and the shootdown of the
/// harts that ran it before the locks go), a switch point between two visits, never two spaces at once; then the walk's end (a supply's is the supply's own last
/// section). It runs to its end whatever became of the caller: the mark it took down would otherwise stay. A frame of its own (KT13).
#[inline(never)]
pub(super) fn walk_run(mut w: ksys::VmoWalk) {
    // (the suite's hook: the walk's mark is up and the thread holds the VMO until released; no lock is held)
    super::spaceop::WALK_PAUSE.point();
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
fn snapshot_run(sc: (kcore::aspace::VmoRef, kcore::aspace::VmoRef)) {
    let mut w = ksys::VmoWalk::EMPTY;
    mem_section(false, |m| ksys::walks::snapshot_walk_begin(m, sc, &mut w));
    walk_run(w);
}

/// One section of the reclaim and swap-out sweeps (T321, T324) with **no `OBJ0`** (OMM4, M33): interrupts off (as under the object lock before: the idle loop
/// runs the passes with them on), the memory session alone (a local one: the sweeps have no caller), and `f` gets OMM3's memory-only context. A step's visits
/// are `visit_section`s (the owner's `AS` through the process table's index, PT2, then the family's). A frame of its own (KT13).
#[inline(never)]
fn pass_section<R>(f: impl FnOnce(&mut ksys::MemCtx<'_, kmem::DirectMap>) -> R) -> R {
    mem_section(true, f)
}

/// One step of the reclaim sweep (T321, `ksys::reclaim`): pick a leaf of a pager's VMO, take the accessed flag from the mappings of the pages it ages and
/// names, and drop the run of victims that no mapping showed used. Each part is a section of its own with nothing held between them (K5). Returns the pages
/// dropped, `None` when no family is due. A frame of its own (KT13).
#[inline(never)]
fn reclaim_step(between: Between) -> Option<u64> {
    let mut step = match pass_section(|c| ksys::reclaim::reclaim_pick(c)) {
        ksys::reclaim::Picked::Nothing => return None,
        ksys::reclaim::Picked::Drained => return Some(0),
        ksys::reclaim::Picked::Step(st) => st,
    };
    loop {
        match pass_section(|c| ksys::reclaim::reclaim_age_next(c, &mut step)) {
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
    if !pass_section(|c| ksys::reclaim::reclaim_settle(c, &step)) {
        return Some(0);
    }
    // (one stretch with interrupts off for the whole run, so that no switch point parks the thread with the VMO busy and its frames detached: a pager's
    // supply and a mapping of the VMO would be refused until it ran again. The run is at most one batch of 64 pages, as a decommit's)
    Some(reclaim_drop(&step, between))
}

/// The drop of a step's run: the kernel's own decommit of a pager VMO's pages, as `vmo_range_call` runs it for the call (A the pages leave the index, B
/// every mapping goes and is shot down, C the frames go back, the pager VMO's job is credited), with no caller. Returns the pages dropped.
///
/// **One stretch with interrupts off and no lock between its sections per `ksys::reclaim::reclaim_drop_hold`** (OMM4, LA5 O2; it was one hold of the old global lock,
/// whose only other effect, keeping other harts out of the lock, is not needed: the VMO's busy mark keeps them off the VMO), which is the whole run for a
/// walk that fits its budget and ends at a `NotYet` of the walk or `DROP_HOLD_VISITS` visits (ASF1, KW1, OD290, OD291; the shootdowns of the visits ran with
/// interrupts off inside the hold before, so their handshake is safe here): nothing inside the stretch is a switch point (a debug kernel checks it: the
/// hart's `no_switch` is raised for the stretch, and `irq::window` and `thread::preempt_point` assert it is down). This pass's own point (`between`) comes
/// after the stretch, and the next takes the walk up from its cursor. The VMO stays busy across that point, as a `vmo_decommit`'s does across its windows.
/// A frame of its own (KT13).
#[inline(never)]
fn reclaim_drop(step: &ksys::reclaim::Step, between: Between) -> u64 {
    let mut run = ksys::reclaim::DropRun::new();
    let mut batch = ksys::RangeBatch::EMPTY;
    loop {
        let was = irq::save_and_disable();
        crate::percpu::no_switch_enter();
        let over = ksys::reclaim::reclaim_drop_hold(
            &mut DropStretch {
                idle: between == Between::Nothing,
            },
            step,
            &mut run,
            &mut batch,
            ksys::reclaim::DROP_HOLD_VISITS,
        );
        crate::percpu::no_switch_leave();
        irq::restore(was);
        if over {
            break;
        }
        between.point();
    }
    reclaim_drop_ended(&run);
    run.dropped
}

/// The drop is over: the VMO it held is free, and the calls it kept off are woken, with no lock held, to make theirs again (NR2). A frame of its own (KT13).
#[inline(never)]
fn reclaim_drop_ended(run: &ksys::reclaim::DropRun) {
    if let Some(vmo) = run.held_vmo() {
        super::fence::ended_range(&[vmo]);
    }
}

/// The kernel's sections of a drop (`ksys::reclaim::DropSections`), inside `reclaim_drop`'s stretch with interrupts off: each part a memory-only section
/// (`pass_section`), each visit a `visit_section` (the owner's `AS` alone, then the family's). No lock is held between two.
struct DropStretch {
    /// The idle hart's pass (`Between::Nothing`): its holds name no thread to lend to (`ksys::reclaim::reclaim_begin`).
    idle: bool,
}

impl ksys::reclaim::DropSections<kmem::DirectMap> for DropStretch {
    fn idle(&self) -> bool {
        self.idle
    }

    fn section<R>(&mut self, f: impl FnOnce(&mut ksys::MemCtx<'_, kmem::DirectMap>) -> R) -> R {
        pass_section(f)
    }

    fn visit(&mut self, batch: &mut ksys::RangeBatch, v: kcore::mapwalk::Visit) {
        visit_section(v.owner, VisitKind::Local, |owners, mem, machine| {
            ksys::vmo_range_unmap_in(owners, mem, machine, (nr::VMO_DECOMMIT, batch), v)
        });
        // (the negative control of the stretch's check: a switch point inside it, which a debug kernel refuses)
        #[cfg(feature = "fault-omm4-point-in-drop")]
        crate::thread::preempt_point();
    }
}

/// What comes between two steps of a reclaim or swap-out pass (KW1).
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Between {
    /// Nothing: the idle loop's pass. Its holds name no thread (NR2: it cannot be switched out, `external_trap`), so a call it keeps off sleeps without a lend; a test
    /// that runs it from a thread (`census_reclaim_pass_has_its_own_path`) gets that too, and no more.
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
    // (HR2: asked whether or not a switch is wanted just now)
    #[cfg(debug_assertions)]
    thread::assert_holds_one("a switch point on a fault's path");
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
    // (the step stays where `pick` put it: a copy of it is a quarter of a KiB of this frame)
    let mut picked = pass_section(|c| ksys::swap::swap_pick(c));
    let step = match &mut picked {
        ksys::reclaim::Picked::Nothing => return None,
        ksys::reclaim::Picked::Drained => return Some(0),
        ksys::reclaim::Picked::Step(st) => st,
    };
    loop {
        match pass_section(|c| ksys::reclaim::reclaim_age_next(c, step)) {
            WalkStep::Visit(v) => {
                visit_section(v.owner, VisitKind::Local, |owners, mem, machine| {
                    ksys::reclaim::reclaim_age_in(owners, mem, machine, step, v)
                });
            }
            // (the step's budget is spent, KW1: this pass's own point, nothing held)
            WalkStep::NotYet => between.point(),
            WalkStep::Done => break,
        }
    }
    let Some((first, end)) = pass_section(|c| ksys::swap::swap_settle(c, step)) else {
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
fn swap_out_page(vmo: kcore::aspace::VmoRef, page: u64, between: Between) -> kcore::swap::Stage {
    let Some((pfn, mut walk)) = pass_section(|c| ksys::swap::swap_out_begin(c, vmo, page)) else {
        return kcore::swap::Stage::GivenUp;
    };
    loop {
        match pass_section(|c| ksys::swap::swap_unmap_next(c, vmo, &mut walk)) {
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
    // (KLIM7: the pass's flush may have carried out a swap pager's death, which retires its area's place for the collector's reap when no slot is in use; the idle
    // loop and the fault path's waits end here, with no call end after them)
    if super::collector::unlinks_pending() {
        super::collector::kick();
    }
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
        pager: u32::try_from(area).unwrap_or(0),
        vmo: kcore::swap::ROOM_VMO,
        page: 0,
        pages: 1,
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
/// until then. A failure, or a caller that was killed meanwhile (seen at the next block), gives the VMO back with every frame and every charge. The begin and the finish are the call's sections (the finish's object made as `ipc::hot::vmo_object_create` makes one, under the caller's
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
        cx.window();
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
#[inline(never)]
fn process_map_call(cx: &mut super::call::CallCx, n: usize, a: [u64; 6]) -> Reply {
    // (NR1, NR9: the checks a clone makes before the call (`tables_current`, `clone_plan`) post no need that outlives them: `map_attempt` and `map_section` drop it, so a need left at the end is the call's own)
    process_map_rounds(cx, n, a)
}

/// `process_map_call`'s rounds. A frame of its own (KT13).
#[inline(never)]
fn process_map_rounds(cx: &mut super::call::CallCx, n: usize, a: [u64; 6]) -> Reply {
    if n == nr::PROCESS_MAP && a[5] & abi::map_flags::REPLACE != 0 {
        return process_replace_call(cx, a);
    }
    // (no bound, and no refusal for the caller, T372, CONCURRENCY rule 1: a round goes on only because another thread of the process did something since the
    // last one, a table freed in the range or the call's handle or region changed, so each round is another thread's progress and the call's own work
    // in it is a slice and a check of at most `PRUNE_RING` records; a lock-free argument, with no lock, flag or wait added)
    let mut taken = None;
    loop {
        match map_attempt(cx, n, a, &mut taken) {
            Attempt::Done(r) => return r,
            Attempt::Small => {
                // (NR9: a small call that plans after all, a VMO grown or a region changed since `map_plan`, is planned again as a large one. The round repeats only
                // because another thread changed the call's VMO, region or handles between the plan and the call: the plan and the check before the final section take no
                // stranger look (`clone_shape`), so this call's own work cannot make the next round differ, and each repeat is that thread's progress, as every round here)
                match mem_table_run(cx, n, a) {
                    (_, true) => cx.window(),
                    (r, false) => return r,
                }
            }
            Attempt::Again => cx.window(),
        }
    }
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
/// target's lock with a shootdown before it is let go and the switch point between batches (a map, a clone or a fault that meets the range meanwhile waits for the
/// REPLACE's end: the range is reserved, NR6), and the swap is one section: a sibling sees the old mapping or the new one, never a hole. A refusal anywhere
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
    super::spaceop::count_adopted(call.adopted);
    let mut stepped = false;
    let r = loop {
        let step = replace_section(cx, None, call.tpid, |c| {
            ksys::process_replace_step(c, &mut call)
        });
        if !core::mem::replace(&mut stepped, true) && step.is_ok() {
            // (the suite's hook: the range is reserved and its first batch cleared; no lock is held)
            super::spaceop::OPS_PAUSE.point();
        }
        match step {
            Ok(true) => {}
            Ok(false) => {
                cx.window(); // (the switch point between two batches)
                continue;
            }
            Err(e) => break Err(e),
        }
        // (NR6: the range is reserved, so nothing came back while the pass ran: the end follows the one pass)
        break replace_section(cx, Some(&a), call.tpid, |c| {
            ksys::process_replace_end(c, &a, &call)
        });
    };
    super::spaceop::count_replace(call.passes());
    if r.is_err() {
        // (the old regions as they were; a target that ended is its teardown's)
        let _ = replace_section(cx, None, call.tpid, |c| {
            ksys::process_replace_abort(c, &call);
            Ok(())
        });
    }
    // (NR5: the replacement's operation ends after its swap or its abort, on every path, and wakes the calls it held off)
    super::spaceop::ended(call.tpid, call.token);
    r
}

/// How one try of a mapping ended.
enum Attempt {
    /// The call's answer.
    Done(Reply),
    /// Not a mapping that needs slices: the ordinary call.
    Small,
    /// What was built is for another call than this one (the handle or the region changed, or the place was taken): it is given back, and the call starts again.
    Again,
}

/// One try of `process_map_call`: the plan, its slices (a section each), and the mapping.
#[inline(never)]
fn map_attempt(
    cx: &mut super::call::CallCx,
    n: usize,
    a: [u64; 6],
    taken: &mut Option<u64>,
) -> Attempt {
    let planned = map_plan(cx, n, a);
    // (NR9: the plan's checks may have posted a look that ran out of budget; it goes on in the call itself, so its need is dropped and what is left at the end is the call's own)
    // (a plan that ended with the refusal carrier keeps its need: `map_plan_held`'s wait for a range call that holds the VMO, NR2)
    if !matches!(&planned, Err(e) if *e == ksys::refuse()) {
        let _ = crate::vmofam::take_need();
    }
    match planned {
        Ok(Some((mut plan, a2))) => map_planned(cx, n, (&mut plan, taken), a2),
        Ok(None) => Attempt::Small,
        Err(e) => Attempt::Done(bad(e)),
    }
}

/// `map_attempt` once planned: the rounds of `ksys::map_rounds` (the slices, then the mapping, built again and asked again while a table in the range is
/// freed meanwhile, T372). A frame of its own (KT13).
#[inline(never)]
fn map_planned(
    cx: &mut super::call::CallCx,
    n: usize,
    (plan, taken): (&mut ksys::TablePlan, &mut Option<u64>),
    a2: [u64; 6],
) -> Attempt {
    let mut ops = KMap {
        cx,
        n,
        a2,
        walk: None,
    };
    match ksys::map_rounds(plan, &mut ops) {
        ksys::MapEnd::Failed(e) => Attempt::Done(bad(e)),
        ksys::MapEnd::Replan => Attempt::Again,
        ksys::MapEnd::Made(r) => {
            let KMap { cx, walk, .. } = ops;
            // (a SNAPSHOT clone's write-protect of its source's mappings, a space at a time, before the call answers: COW1, T335 C)
            if let Some(sc) = walk {
                snapshot_run(sc);
            }
            map_finish(cx, (plan, taken), r)
        }
    }
}

/// The kernel's sections of a large mapping (`ksys::MapOps`).
struct KMap<'a> {
    cx: &'a mut super::call::CallCx,
    n: usize,
    a2: [u64; 6],
    walk: Option<(kcore::aspace::VmoRef, kcore::aspace::VmoRef)>,
}

impl ksys::MapOps<Reply> for KMap<'_> {
    fn build(&mut self, plan: &mut ksys::TablePlan) -> Result<(), Status> {
        map_build(self.cx, plan)
    }
    fn undo(&mut self, plan: &mut ksys::TablePlan) {
        map_undo(self.cx, plan);
    }
    fn finish(&mut self, plan: &ksys::TablePlan) -> ksys::MapRound<Reply> {
        match map_final(self.cx, (self.n, self.a2), plan, &mut self.walk) {
            Final::Made(r) => ksys::MapRound::Made(r),
            Final::Redo => ksys::MapRound::Redo,
            Final::Replan => ksys::MapRound::Replan,
        }
    }
    fn window(&mut self) {
        self.cx.window();
    }
}

/// What the final section of a large mapping found.
enum Final {
    /// The mapping was tried, and this is the call's answer.
    Made(Reply),
    /// A table in the plan's range may have been freed since: build what is missing and try again.
    Redo,
    /// The plan is for another call than this one: give it back and plan again.
    Replan,
}

/// Every slice of `plan`'s tables, each a section of its own (the target's space alone) with the switch point between. A frame of its own (KT13).
#[inline(never)]
pub(super) fn map_build(
    cx: &mut super::call::CallCx,
    plan: &mut ksys::TablePlan,
) -> Result<(), Status> {
    loop {
        let tpid = plan.tpid;
        if call_section(cx, (false, Sp::One(tpid)), |c| ksys::tables_step(c, plan))? {
            return Ok(());
        }
        cx.window();
    }
}

/// What the final section said, and the slices given back when the call failed or went stale. A frame of its own (KT13).
#[inline(never)]
fn map_finish(
    cx: &mut super::call::CallCx,
    (plan, taken): (&mut ksys::TablePlan, &mut Option<u64>),
    made: Reply,
) -> Attempt {
    match made {
        Ok((first, second)) => Attempt::Done(Ok((plan.placed.or(first), second))),
        // (the place is taken by a sibling since: place again. The same place refused again is not a sibling's doing: INVALID_ARGS is the call's answer, so
        // that no refusal that does not depend on the place can go round for ever, T372)
        Err(x) if plan.placed.is_some() && x.0 == Status::InvalidArgs && *taken != plan.placed => {
            *taken = plan.placed;
            map_undo(cx, plan);
            Attempt::Again
        }
        Err(x) => {
            map_undo(cx, plan);
            Attempt::Done(Err(x))
        }
    }
}

/// `process_map_call`'s first part: the plan, and the arguments the final call is made with (an ANYWHERE mapping names its place). The handles resolved first
/// (the target's space, or a clone's source and target, T335), with no lock (OMM3).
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
    plan(cx)
}

/// Give back every slice of `plan` (each a section of its own, the target's space alone, with the switch point between).
#[inline(never)]
pub(super) fn map_undo(cx: &mut super::call::CallCx, plan: &mut ksys::TablePlan) {
    loop {
        let tpid = plan.tpid;
        if call_section(cx, (false, Sp::One(tpid)), |c| {
            ksys::tables_undo_step(c, plan)
        }) {
            return;
        }
        cx.window();
    }
}

/// The mapping itself, its tables built, in one section that resolves the handles again and holds the spaces they name (P2: `tables_current`'s generation check,
/// with the target's presence from the index and its end from its cell, no lock); `Redo` or `Replan` when the tables are no longer the ones it needs.
#[inline(never)]
fn map_final(
    cx: &mut super::call::CallCx,
    (n, a): (usize, [u64; 6]),
    plan: &ksys::TablePlan,
    walk: &mut Option<(kcore::aspace::VmoRef, kcore::aspace::VmoRef)>,
) -> Final {
    call_section(cx, (false, Sp::Call(n, &a)), |c| {
        let r = match ksys::map_section(c, n, &a, plan) {
            ksys::MapRound::Made(r) => r,
            ksys::MapRound::Redo => return Final::Redo,
            ksys::MapRound::Replan => return Final::Replan,
        };
        // (the walker, this thread, was set in the hold that put the fence up: `Vmos::snapshot_fence`, OMM2)
        *walk = c.machine.take_snapshot();
        Final::Made(r)
    })
}

/// `process_unmap` (T207 PR 3b): the regions are marked dying under the locks of the call (every failure is there), then the mappings go a batch at a
/// time, each batch under the target's address-space lock and the memory locks with a shootdown before they are let go, and the switch point between
/// two batches. A sibling that touches the range meanwhile takes an exception (a dying region is no region). A step finds the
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
    // (the suite's hook: the regions are marked dying and no step is made; no lock is held)
    super::spaceop::OPS_PAUSE.point();
    let mut r = part(cx, false);
    while r == Ok(false) {
        cx.window();
        r = part(cx, false);
    }
    // (NR5: the unmap's steps are over, done or stopped by a kill or by the target's end; its operation ends here, on every path, so that what it holds off wakes
    // (a REPLACE that waited for its regions adopts the ones a killed unmapper left). The tables below are not what a held-off call waits for)
    super::spaceop::ended(call.tpid, call.token);
    // (the end runs on every path: what the unmap did not finish is given back, and a target that is gone has nothing to give: T297)
    while part(cx, true) == Ok(false) {
        cx.window();
    }
    match r {
        Ok(_) => Ok((None, None)),
        Err(e) => bad(e),
    }
}

/// `process_protect` (T207 PR 3b): the regions take their new permissions under the locks of the call (every failure is there), then the page-table
/// entries follow a batch at a time under the target's address-space lock, with the switch point between batches; the shootdown and the
/// instruction-cache sync come before the call returns (M9). A step finds the target's end in its cell (P3), and a caller that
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
        cx.window();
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
#[inline(never)]
fn mem_table_call(cx: &mut super::call::CallCx, n: usize, a: [u64; 6]) -> Reply {
    mem_table_run(cx, n, a).0
}

/// `mem_table_call`, and whether the call left the mark that its mapping needs its tables planned (`Machine::plans_in_call`). A frame of its own (KT13).
#[inline(never)]
fn mem_table_run(cx: &mut super::call::CallCx, n: usize, a: [u64; 6]) -> (Reply, bool) {
    // (`resource_swap` holds it too: the paying job's handle is looked up and charged in one hold, so no close of it frees the job between, OMM3)
    let inserts = matches!(n, nr::VMO_CREATE_CHILD | nr::FILE_COPY | nr::RESOURCE_SWAP);
    let mut walk = None;
    let (r, stale) = call_section(cx, (inserts, Sp::Call(n, &a)), |c| {
        let r = ksys::mem_call(n, a, c).unwrap_or_else(|| bad(Status::BadSyscall));
        walk = c.machine.take_snapshot();
        (r, ksys::Machine::take_tables_stale(c.machine))
    });
    if let Some(sc) = walk {
        snapshot_run(sc);
    }
    (r, stale)
}

/// `object_set_name` of a thread, after the call (OF6): the name goes into the scheduler's record now that the memory locks are dropped. BAD_STATE if the scheduler has
/// forgotten the thread (nothing else changed). A frame of its own (KT13).
#[inline(never)]
pub(super) fn give_label((tid, name): (kcore::sched::Tid, kcore::name::DisplayName)) -> Reply {
    if thread::set_user_name(tid, name) {
        Ok((None, None))
    } else {
        Err((Status::BadState, None, None))
    }
}

/// After a call, and before a thread blocks or ends: what the thread owes before it runs on. The copies it logged are synced by it (COW1,
/// T335 slice E, OD285: `copy_sync`); one look at its own record when it owes nothing. The points between its sections are preemption points
/// (`irq::window`): a page fault's path runs [`cow_sync_fault`]. Nothing of other calls' is done here (OMM4: the dying VMOs' pages and the pagers' dirty
/// notices are the memory worker's, `deferred::DRAIN_WORK` and `NOTICE_WORK`; ODV1: the device work is the device worker's).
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
    // (ODV1: a device domain whose last handle went is the device worker's to finish: nothing of it is done here. The negative control does it again)
    #[cfg(feature = "fault-deferred-on-tail")]
    crate::iommu::device_unit_inline();
    if !crate::percpu::owed(|_, o| o.is_pending()) {
        return;
    }
    copy_sync(between);
}

/// Write one dirty notice that is owed, or end the waits of a pager VMO that went (T317 and AVR2, `ksys::pager::pager_take_owed` and `pager_tell`), on the memory worker (OMM4, `deferred::NOTICE_WORK`): the pop of the next family
/// that owes one (`VMOSTORE`, the store's consumer), its section, then its pager's `OBJ` (`alive`, the end) and the write (the channel's two `OBJ`s, `PORTQ` if a
/// port is bound, the message's charge); no `OBJ0`. Interrupts off for the step (the write's and a step's epoch read sections assert them off, and the family's section
/// opened under the pager's `OBJ` take ends after it). False when nothing is owed. A frame of its own (KT13).
#[inline(never)]
pub(crate) fn send_notice() -> bool {
    let Some(mut env) = super::pagers::KernelEnv::new() else {
        return false;
    };
    // (the pop and the take, with interrupts off as before)
    let owed = irq::off(|| {
        let mut mem = crate::vmofam::Session::local();
        let owed = ksys::pager::pager_take_owed(&mut mem);
        drop(mem);
        owed
    });
    let Some(owed) = owed else {
        return false;
    };
    // (interrupts off, as a call's own steps run: a dirty notice's write and a step's epoch read sections assert it, and a step's wait for a walk is the call's own wait, which a thread
    // with interrupts off makes as it does in a call. AVR2: a pager VMO that went ends the waits for its pages, and the steps of the requests among them run here)
    irq::off(|| {
        let mut mem = crate::vmofam::Session::local();
        ksys::pager::pager_tell(&mut env, &mut mem, owed);
        drop(mem);
    });
    true
}

/// The running thread's copy sync (T335 section 3 (5), slice E, OD285): its own space's translations a copy-on-write fault replaced are dropped on every
/// hart that ran the space (MM8), then, for each family it logged into (`kcore::cowsync::Owed`), each entry **it** logged is taken under the family's
/// lock alone and walked over the node's mappings and every node's below it (`MapperWalk`, node-major, the bound read in the hold that took the entry),
/// one space at a time: the owner's `AS` alone, then the family's, its translations of that node cleared and its harts shot down before the locks go
/// (TLB2), with a point between sections (`copy_sync_point`: `between`'s point). No other thread takes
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
        // (the family's log is kept by thread: a section takes the thread's own next entry by one search, and looks at no other thread's, VID3, KW1)
        loop {
            let mut w = ksys::VmoWalk::EMPTY;
            match mem_section(true, |m| ksys::walks::copy_next_in(m, (fam, me), &mut w)) {
                ksys::walks::CopyNext::Begun => {}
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
            while mem_section(true, |m| ksys::walks::walk_end_in(m, &w)) {
                copy_sync_point(between);
            }
        }
    }
}

/// The stranger look (`kcore::aspace::Vmos::strangers_check`) a killed thread's call kept in the family of VMO `vmo` is not going to be asked for again:
/// it goes (ASF1, OD292), in a memory-only section (OMM3: no `OBJ0`). A frame of its own (KT13).
#[inline(never)]
pub(super) fn look_abandon(vmo: kcore::aspace::VmoRef, look: u64) {
    // (no uid check, `MemAccess::family_of`: the look is removed by its key, a thread's id, which never repeats (CNT1); a family that took the place since has no look
    // of that key, and one that is gone has none to remove)
    mem_section(true, |m| m.mem.family_of(vmo).vmos.strangers_abandon(look));
}

/// The point between two sections of the copy sync (KW1, ASF1, OD290), its caller's (M37, M40, OMM3): in a call's tail a preemption point (`irq::window`); on a
/// **page fault's path** a switch point with no lock held (`Between::Switch`: X7 keeps a window off it). So no stretch of the sync under any lock is longer than
/// one section, whatever the number of spaces that map what the thread copied.
#[inline(never)]
fn copy_sync_point(between: Between) {
    between.point();
}

#[inline(never)] // (a frame of its own, not folded into `process_call`: KT13, T172)
pub(super) fn process_kill(a: [u64; 6]) -> Reply {
    let ph = Handle(a[0]);
    let code = a[1] as i32;
    // (OLF3: no `OBJ0`. The target is read from the caller's own handle and the process table, inside a read section; a target that ends between
    // this look and the kill is a kill of a process already gone, which does nothing)
    let s = super::shared();
    let me = super::own_pid().ok_or((Status::BadState, None, None))?;
    let tpid = irq::off(|| {
        let _pin = klock::kdomain::pin();
        ksys::kill_target(&s.reg, &s.procs, me, ph)
    })
    .map_err(|e| (e, None, None))?;
    if tpid == me {
        exit_process(code);
    }
    // (a kill cannot be refused and allocates nothing, T257: a started process's threads are woken sixteen at a time, an unstarted one's teardown
    // is an item of its record, pushed to the teardown worker (OLF3), and has its sweep's room from `process_create`)
    request_kill(tpid, code);
    Ok((None, None))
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

/// `vmo_read_async(vmo, offset, length, job) -> request` (AVR2, OD416), with no `OBJ0` (OMM3): the request made, charged and its handle inserted in one section of the caller's
/// `HT` (nothing made on an error), then **its first step** with no lock held. A frame of its own (KT13).
#[inline(never)]
pub(super) fn vmo_read_async_call(cx: &mut super::call::CallCx, a: [u64; 6]) -> Reply {
    let me = thread::current();
    let who = (me, thread::effective_priority_of(me).unwrap_or(0));
    let made = call_section(cx, (true, Sp::None), |c| {
        let handles = c.handles.ok_or(Status::BadState)?;
        ksys::aread::create_in(&mut c.objs, (handles, c.job), &mut *c.mem, who, &a)
    })
    .map_err(|e| (e, None, None))?;
    // (the step may wait for a walk's fence, and collects nothing into the call's section)
    let _ = cx.park();
    super::pagers::read_request_first_step(made.addr);
    Ok((Some(made.handle.0), None))
}

/// `stream_create(vmo, flags, seek, job) -> stream` (STR1, OD394), with no `OBJ0` (OMM3): the stream's record made in the VMO's file and its object and handle made in one section of the
/// caller's `HT` (nothing made on an error). A frame of its own (KT13).
#[inline(never)]
pub(super) fn stream_create_call(cx: &mut super::call::CallCx, a: [u64; 6]) -> Reply {
    let made = call_section(cx, (true, Sp::None), |c| {
        let handles = c.handles.ok_or(Status::BadState)?;
        ksys::stream::create_in(&mut c.objs, (handles, c.job), &mut *c.mem, &a)
    })
    .map_err(|e| (e, None, None))?;
    Ok((Some(made.0), None))
}

/// `vmo_create_maker(vmo, job) -> maker` (STR15), with no `OBJ0` (OMM3): the pre-check in one section of the VMO's family, the new object made with no handle, its claim in one take of its `OBJ` (with a section of the
/// family inside), then its handle in the caller's `HT` (nothing made on an error). A frame of its own (KT13).
#[inline(never)]
pub(super) fn vmo_create_maker_call(cx: &mut super::call::CallCx, a: [u64; 6]) -> Reply {
    let made = call_section(cx, (true, Sp::None), |c| {
        let handles = c.handles.ok_or(Status::BadState)?;
        ksys::stream::create_maker_in(&mut c.objs, (handles, c.job), &mut *c.mem, &a)
    })
    .map_err(|e| (e, None, None))?;
    Ok((Some(made.0), None))
}

/// `file_create(vmo, rights, job) -> file` (STR7, OD396; STR20), with no `OBJ0` (OMM3): the File's place in the file's counts and its reference in one section of the VMO's family, then its object and
/// handle in one section of the caller's `HT` (nothing made on an error), then the maker's level settled under its `OBJ`. A frame of its own (KT13).
#[inline(never)]
pub(super) fn file_create_call(cx: &mut super::call::CallCx, a: [u64; 6]) -> Reply {
    let made = call_section(cx, (true, Sp::None), |c| {
        let handles = c.handles.ok_or(Status::BadState)?;
        ksys::stream::create_file_in(&mut c.objs, (handles, c.job), &mut *c.mem, &a)
    })
    .map_err(|e| (e, None, None))?;
    Ok((Some(made.0), None))
}

/// `stream_seek(stream, whence, offset) -> position` and `stream_set_flags(stream, flags)` (STR1): the stream's own words, changed in one section of its VMO's family. A frame of its
/// own (KT13).
#[inline(never)]
pub(super) fn stream_word_call(cx: &mut super::call::CallCx, seek: bool, a: [u64; 6]) -> Reply {
    call_section(cx, (false, Sp::None), |c| {
        let handles = c.handles.ok_or(Status::BadState)?;
        if seek {
            ksys::stream::seek_in(&c.objs, handles, &mut *c.mem, &a).map(|p| (Some(p), None))
        } else {
            ksys::stream::set_flags_in(&c.objs, handles, &mut *c.mem, &a).map(|()| (None, None))
        }
    })
    .map_err(|e| (e, None, None))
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

/// The first section of `pager_supply`: everything checked and the source marked, in `call`. The walker (this thread) is set in the hold that marks the source
/// (`Vmos::supply_hold`, OMM2; a thread its fence holds off lends to this one, OD284). A frame of its own (KT13).
#[inline(never)]
fn supply_begin(
    cx: &mut super::call::CallCx,
    a: [u64; 6],
    call: &mut ksys::pager::SupplyCall,
) -> Result<(), Status> {
    call_section(cx, (false, Sp::None), |c| {
        let ksys::CallCtx {
            objs, handles, mem, ..
        } = c;
        let caller = pager_caller(objs, *handles)?;
        ksys::pager::pager_supply_begin(caller, &mut **mem, a, call)
    })
}

/// The last part of `pager_supply` (NR3): the frames move a batch at a time, the waits of the pages moved end after each section (P7, OMM1: **then** the waits
/// end, under the pager's `OBJ` alone), and a destination another call holds off after pages moved is waited for here, with no lock held, lending the holder this
/// thread's priority (`fence::wait`, as the kernel's remake waits for it); the supply then goes on from the pages moved. The source's mark stays up meanwhile (the
/// supply is in progress) and goes at the end, whatever the end was (a kill included): the threads it held off are woken, and their lends to this thread go. A
/// frame of its own (KT13).
#[inline(never)]
fn supply_finish(
    call: &ksys::pager::SupplyCall,
    prog: &mut ksys::pager::SupplyProgress,
) -> SupplyFlow {
    let r = loop {
        let outcome = supply_steps(call, prog);
        // (the need the refusal posted is taken before the waits end: ending them may run other processes' steps on this thread)
        let need = if outcome == ksys::pager::SupplyOutcome::Wait {
            crate::vmofam::take_need()
        } else {
            None
        };
        if let Some(ending) = ksys::pager::pager_supply_ending(call, prog) {
            if let Some(mut env) = super::pagers::KernelEnv::new() {
                ksys::pager::end_waits(&mut env, &ending);
            }
        }
        match outcome {
            ksys::pager::SupplyOutcome::More => supply_pause_hook(prog),
            ksys::pager::SupplyOutcome::Wait => {
                // (no need: the destination went, and the next step answers BAD_HANDLE. The wait does not stop for a suspension: this thread holds the source's
                // mark, and is killed out of it)
                match need {
                    Some(need) if need.kind() == kcore::aspace::NeedKind::Fence => {
                        supply_stat_wait(false);
                        if !super::fence::wait_holding(need) {
                            supply_stat_wait(true);
                            // (killed: the pages moved stay moved, the rest stay with the source)
                            break Err(Status::Interrupted);
                        }
                    }
                    // (T389: the next source page is out on swap and the destination lacks it: the caller waits for the swap read, a frame shallower than this one)
                    Some(need) if need.kind() == kcore::aspace::NeedKind::Page => {
                        return SupplyFlow::Swap(need);
                    }
                    _ => {}
                }
            }
            ksys::pager::SupplyOutcome::Done(r) => break r,
        }
    };
    SupplyFlow::Done(r)
}

/// What `supply_finish` came to (T389).
enum SupplyFlow {
    /// The supply is over, with the call's answer (`supply_over` follows).
    Done(Result<(), Status>),
    /// The next source page is out on swap and the destination lacks it: wait for its swap read with this need, then call `supply_finish` again (it goes on from the pages moved).
    Swap(kcore::aspace::PagerNeed),
}

/// The end of a supply, whatever it came to: the source's mark goes, the threads it held off are woken and their lends to this thread go. A frame of its own (KT13).
#[inline(never)]
fn supply_over(call: &ksys::pager::SupplyCall) {
    mem_section(false, |m| ksys::pager::pager_supply_end(&mut *m.mem, call));
    super::fence::ended(&[call.source()]);
}

/// The wait of `supply_finish` for a source page's swap read (T389): `Ok` when the page is back (or its wait is no longer needed), the answer of the wait otherwise;
/// a kill is INTERRUPTED. A frame of its own (KT13).
#[inline(never)]
fn supply_wait_swap(need: kcore::aspace::PagerNeed) -> Result<(), Status> {
    super::pagers::pager_wait_page_as(need, true, false)?;
    if super::lifecycle::killed_now().is_some() {
        return Err(Status::Interrupted);
    }
    Ok(())
}

/// The batches of `supply_finish` in one section of the families (the frames of each in its own frame, KT13): up to the first step that is not `More`. A kernel built
/// with the suite's hook stops after the first batch of a supply it was asked to pause (`supply_pause_hook`).
#[inline(never)]
fn supply_steps(
    call: &ksys::pager::SupplyCall,
    prog: &mut ksys::pager::SupplyProgress,
) -> ksys::pager::SupplyOutcome {
    mem_section(false, |m| loop {
        let outcome = ksys::pager::pager_supply_step(&mut *m.mem, call, prog);
        if outcome != ksys::pager::SupplyOutcome::More || supply_hook_armed() {
            return outcome;
        }
    })
}

/// The thread (its id plus one, 0: none) whose next `pager_supply` pauses after its first batch (`debug_stat` 423, test kernels: the suite's
/// `a_supply_held_off_part_way_waits_and_finishes` makes its order certain, a holder of the destination put up between two batches).
#[cfg(not(all(feature = "release", not(feature = "release-suite"))))]
static SUPPLY_PAUSE: AtomicU64 = AtomicU64::new(0);
/// The supplies paused at the hook since boot (`debug_stat` 424), and the release the test gives the paused one (`debug_stat` 425).
#[cfg(not(all(feature = "release", not(feature = "release-suite"))))]
static SUPPLY_PAUSED: AtomicU64 = AtomicU64::new(0);
#[cfg(not(all(feature = "release", not(feature = "release-suite"))))]
static SUPPLY_GO: AtomicU64 = AtomicU64::new(0);

/// The waits for a destination's holder entered since boot (`debug_stat` 426) and the supplies a kill ended inside such a wait (427): the suite's positive controls
/// that its test reached the wait.
#[cfg(not(all(feature = "release", not(feature = "release-suite"))))]
static SUPPLY_WAITS: AtomicU64 = AtomicU64::new(0);
#[cfg(not(all(feature = "release", not(feature = "release-suite"))))]
static SUPPLY_KILLED: AtomicU64 = AtomicU64::new(0);

/// `debug_stat` 423 to 427 (the suite's hook in `supply_finish`): 423 arms the calling thread's next supply (0 returned), 424 reads the count of supplies paused, 425
/// releases the paused one. Test kernels and the release-suite kernel only (the others answer 0).
pub(super) fn supply_hook_stat(which: u64) -> u64 {
    #[cfg(not(all(feature = "release", not(feature = "release-suite"))))]
    {
        match which {
            423 => {
                SUPPLY_GO.store(0, Ordering::SeqCst);
                SUPPLY_PAUSE.store((thread::current() as u64).wrapping_add(1), Ordering::SeqCst);
                0
            }
            // (428: arms the next supply of any thread: a child process that has no debug resource of its own)
            428 => {
                SUPPLY_GO.store(0, Ordering::SeqCst);
                SUPPLY_PAUSE.store(u64::MAX, Ordering::SeqCst);
                0
            }
            424 => SUPPLY_PAUSED.load(Ordering::SeqCst),
            426 => SUPPLY_WAITS.load(Ordering::SeqCst),
            427 => SUPPLY_KILLED.load(Ordering::SeqCst),
            _ => {
                SUPPLY_GO.store(1, Ordering::SeqCst);
                0
            }
        }
    }
    #[cfg(all(feature = "release", not(feature = "release-suite")))]
    {
        let _ = which;
        0
    }
}

/// Is a pause asked for the calling thread's supply?
fn supply_hook_armed() -> bool {
    #[cfg(not(all(feature = "release", not(feature = "release-suite"))))]
    {
        matches!(SUPPLY_PAUSE.load(Ordering::SeqCst), u64::MAX)
            || SUPPLY_PAUSE.load(Ordering::SeqCst) == (thread::current() as u64).wrapping_add(1)
    }
    #[cfg(all(feature = "release", not(feature = "release-suite")))]
    {
        false
    }
}

/// The suite's counters of waits (test kernels only): a wait entered, or one a kill ended.
fn supply_stat_wait(killed: bool) {
    #[cfg(not(all(feature = "release", not(feature = "release-suite"))))]
    {
        let c = if killed {
            &SUPPLY_KILLED
        } else {
            &SUPPLY_WAITS
        };
        c.fetch_add(1, Ordering::SeqCst);
    }
    #[cfg(all(feature = "release", not(feature = "release-suite")))]
    let _ = killed;
}

/// The suite's pause between two batches (test kernels only): with the supply's first batch done and no lock held, the thread says so (`debug_stat` 424) and
/// yields until the test releases it (425). Not a wait of the system: a hook that makes an order certain.
fn supply_pause_hook(prog: &ksys::pager::SupplyProgress) {
    #[cfg(not(all(feature = "release", not(feature = "release-suite"))))]
    if prog.cur.done > 0 && supply_hook_armed() {
        SUPPLY_PAUSE.store(0, Ordering::SeqCst);
        SUPPLY_PAUSED.fetch_add(1, Ordering::SeqCst);
        // (asleep in 1 ms naps, not spinning: the suite runs busy threads beside it, and a test hook is no reason to hold a hart)
        while SUPPLY_GO.swap(0, Ordering::SeqCst) == 0 && super::lifecycle::killed_now().is_none() {
            // (a test's hook: the call keeps what it holds, as a preempted one would)
            thread::bounded_sleep(|| {
                thread::wait_unstopping(
                    || SUPPLY_GO.load(Ordering::SeqCst) != 0,
                    || thread::Registered::Yes,
                    thread::now_ns().saturating_add(1_000_000),
                )
            });
        }
    }
    #[cfg(all(feature = "release", not(feature = "release-suite")))]
    let _ = prog;
}

/// `pager_supply(pager, vmo, offset, length, source, source_offset)` (MM9). A partly done supply still ends the waits of the pages it moved.
///
/// Three parts (T335 C, `ksys::walks`): the first section checks everything and marks the source (from here a fault on it waits, and a call that would
/// change it waits for the supply, lending, and is made again: OD284); the walk takes the source's pages out of every space that maps them, a space at a time with a switch point between; the
/// last section moves the frames and takes the mark down, whatever became of the caller meanwhile.
#[inline(never)] // (a frame of its own, not folded into `process_call`: KT13, T172)
pub(super) fn pager_supply_call(cx: &mut super::call::CallCx, a: [u64; 6]) -> Reply {
    let mut call = ksys::pager::SupplyCall::EMPTY;
    if let Err(e) = supply_begin(cx, a, &mut call) {
        return bad(e);
    }
    // (the walk and the moves below wait for another call's fence and for a swap read, and collect nothing into the call's section: it goes back now)
    let _ = cx.park();
    walk_run(call.walk);
    let mut prog = ksys::pager::SupplyProgress::default();
    // (T389: a source page out on swap is waited for here, between two parts of the supply, holding the source's mark: nothing swaps it out meanwhile. The area's death, a failed read
    // and a starved read end the call with their statuses, a kill or an interrupt with INTERRUPTED; the pages moved stay moved. A suspension does not stop the wait: the thread holds the mark)
    let r = loop {
        match supply_finish(&call, &mut prog) {
            SupplyFlow::Done(r) => break r,
            SupplyFlow::Swap(need) => {
                if let Err(e) = supply_wait_swap(need) {
                    break Err(e);
                }
            }
        }
    };
    supply_over(&call);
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
/// permission away a space at a time, with a switch point between (T335 C, `ksys::walks`); its end takes the mark down.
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

/// `vmo_seal(vmo, seals)` (DSC4, OD428): one section adds the seals (`ksys::vmo_seal_in`, under the VMO's family's lock and the caller's handle table, no other lock class). There is no walk:
/// `WRITE` is refused while a writable mapping lives, and a mapping made later asks the VMO in its own section. A range call, a supply or a walk that holds the VMO is a refusal the kernel
/// waits out, lending the caller's priority, and makes the call again (the fence, OD439). A frame of its own (KT13).
#[inline(never)] // (a frame of its own, not folded into `process_call`: KT13, T172)
pub(super) fn vmo_seal_call(cx: &mut super::call::CallCx, a: [u64; 6]) -> Reply {
    call_section(cx, (false, Sp::None), |c| ksys::vmo_seal_in(c, a))
        .map(|()| (None, None))
        .or_else(bad)
}

/// `pager_writeback_done(pager, vmo, offset, length) -> pages, unpaid` (T317, STR5), with no `OBJ0` (OMM3).
#[inline(never)] // (a frame of its own, not folded into `process_call`: KT13, T172)
pub(super) fn pager_writeback_done_call(cx: &mut super::call::CallCx, a: [u64; 6]) -> Reply {
    let (n, unpaid) = call_section(cx, (false, Sp::None), |c| {
        let ksys::CallCtx {
            objs, handles, mem, ..
        } = c;
        let caller = pager_caller(objs, *handles)?;
        ksys::pager::pager_writeback_done_in(caller, &mut **mem, a)
    })
    .map_err(|e| (e, None, None))?;
    Ok((Some(n), Some(unpaid)))
}

/// `pager_fail(pager, vmo, offset, length, status)` (MM9), with no `OBJ0` (OMM3).
#[inline(never)] // (a frame of its own, not folded into `process_call`: KT13, T172)
pub(super) fn pager_fail_call(cx: &mut super::call::CallCx, mut a: [u64; 6], kind: u64) -> Reply {
    // (`pager_fail` ignores its sixth register, as it always did; `pager_fail_grant` is the grant kind's call: STR2)
    a[5] = kind;
    let e = call_section(cx, (false, Sp::None), |c| {
        let ksys::CallCtx {
            objs, handles, mem, ..
        } = c;
        let caller = pager_caller(objs, *handles)?;
        ksys::pager::pager_fail_check(caller, &mut **mem, a)
    })
    .map_err(|e| (e, None, None))?;
    // (OMM1: the waits end under the pager's `OBJ` alone, after the call's section; a read request's step may wait for a walk's fence)
    let _ = cx.park();
    if let Some(mut env) = super::pagers::KernelEnv::new() {
        ksys::pager::end_waits(&mut env, &e);
        // (STR10, B3: the faults a refusal left waiting are asked for again, on the channel before this call returns)
        if e.calls_only {
            let mut mem = crate::vmofam::Session::local();
            ksys::pager::flush_after_fail(&mut env, &mut mem, &e);
        }
    }
    Ok((None, None))
}

/// `pager_attach_grants(pager, vmo, key)` and `pager_revoke(pager, vmo, offset) -> limit` (STR2), with no `OBJ0` (OMM3): one section of the family each, no wake owed (a revoke never
/// ends a wait: it lowers a limit). A frame of its own (KT13).
#[inline(never)]
pub(super) fn pager_grant_word_call(cx: &mut super::call::CallCx, n: usize, a: [u64; 6]) -> Reply {
    call_section(cx, (false, Sp::None), |c| {
        let ksys::CallCtx {
            objs, handles, mem, ..
        } = c;
        let caller = pager_caller(objs, *handles)?;
        if n == nr::PAGER_REVOKE {
            ksys::pager::pager_revoke_in(caller, &mut **mem, a).map(|l| (Some(l), None))
        } else {
            ksys::pager::pager_attach_grants_in(caller, &mut **mem, a).map(|()| (None, None))
        }
    })
    .map_err(|e| (e, None, None))
}

/// `pager_grant(pager, vmo, offset, length) -> limit` (STR2), with no `OBJ0` (OMM3): the limit raised in one section of the file's family, then the waits the new limit covers end under the
/// pager's `OBJ` alone (P7: the limit moved first, so a waiter that looked before is linked before the scan, one that looks after sees the limit). A frame of its own (KT13).
///
/// **A pager's own VMO (STR4)** is granted a leaf's worth of pages a step, each step one section, its waits ended after it, with a preemption point between two (KW1: a range of
/// `MAX_PAGER_RANGE_PAGES` pages is 256 steps): the call answers the bytes granted. A step refused after some were granted ends the call with what was granted (the bytes before it stay granted).
#[inline(never)]
pub(super) fn pager_grant_call(cx: &mut super::call::CallCx, a: [u64; 6]) -> Reply {
    let (value, stepped) = pager_grant_step(cx, a).map_err(|e| (e, None, None))?;
    if !stepped {
        return Ok((Some(value), None));
    }
    let mut done = value;
    while done < a[3] {
        cx.window();
        let mut next = a;
        next[2] = a[2].saturating_add(done);
        next[3] = a[3].saturating_sub(done);
        match pager_grant_step(cx, next) {
            Ok((n, _)) => done = done.saturating_add(n),
            // (the bytes granted stay granted: a partial success, as a transfer's)
            Err(_) => break,
        }
    }
    Ok((Some(done), None))
}

/// One section of `pager_grant` and the end of the waits it covers. A frame of its own (KT13).
#[inline(never)]
fn pager_grant_step(cx: &mut super::call::CallCx, a: [u64; 6]) -> Result<(u64, bool), Status> {
    let (value, e, stepped) = call_section(cx, (false, Sp::None), |c| {
        let ksys::CallCtx {
            objs, handles, mem, ..
        } = c;
        let caller = pager_caller(objs, *handles)?;
        ksys::pager::pager_grant_in(caller, &mut **mem, a)
    })?;
    let _ = cx.park();
    end_grant_waits(&e);
    Ok((value, stepped))
}

/// End the waits of a grant step, under the pager's `OBJ` alone, with no section open. A frame of its own (KT13).
#[inline(never)]
fn end_grant_waits(e: &ksys::pager::Ending) {
    if let Some(mut env) = super::pagers::KernelEnv::new() {
        ksys::pager::end_waits(&mut env, e);
    }
}

/// `pager_writeback_fail(pager, vmo, offset, length) -> pages` (STR4), with no `OBJ0` (OMM3): the pages in transit are dirty again in one section of the file's family, then the grant waits for them end under
/// the pager's `OBJ` alone (they look again: the page is dirty). A frame of its own (KT13).
#[inline(never)]
pub(super) fn pager_writeback_fail_call(cx: &mut super::call::CallCx, a: [u64; 6]) -> Reply {
    let (n, e) = call_section(cx, (false, Sp::None), |c| {
        let ksys::CallCtx {
            objs, handles, mem, ..
        } = c;
        let caller = pager_caller(objs, *handles)?;
        ksys::pager::pager_writeback_fail_in(caller, &mut **mem, a)
    })
    .map_err(|e| (e, None, None))?;
    let _ = cx.park();
    end_grant_waits(&e);
    Ok((Some(n), None))
}

/// `swap_attach(swap, pager, window, window_pages, slots, scope)` (T324, OD254): register a pager as a swap area. Every family is marked due for the swap-out
/// sweep afterwards (the pages it already has are candidates now).
#[inline(never)] // (a frame of its own, not folded into `process_call`: KT13, T172)
pub(super) fn swap_attach_call(cx: &mut super::call::CallCx, a: [u64; 6]) -> Reply {
    // (KLIM7: three steps. The arguments are checked in a section of the caller's handles, in the order of SYSCALLS.md; then the area's map is charged to the
    // caller's job and made, **outside any section and gate**, with a preemption point between its blocks (it is up to 33,289 of them); then the section is
    // entered again, the check made again (what it names may have changed meanwhile, and then the call's answer is the one for what is there now) and the area
    // made with the map)
    let job = cx.job;
    let slots = call_section(cx, (true, Sp::None), |c| {
        let ksys::CallCtx {
            objs, handles, mem, ..
        } = c;
        let caller = pager_caller(objs, *handles)?;
        ksys::swap::swap_attach_check(caller, &mut **mem, a).map(|at| at.slots())
    })
    .map_err(|e| (e, None, None))?;
    swap_attach_made(cx, a, job, slots).map_err(|e| (e, None, None))?;
    crate::vmofam::swap_mark_all_due();
    Ok((None, None))
}

/// The map made, then the area made with it (the second and third steps of `swap_attach_call`); a map the attach did not take is dropped.
#[inline(never)] // (a frame of its own: KT13)
fn swap_attach_made(
    cx: &mut super::call::CallCx,
    a: [u64; 6],
    job: kcore::job::JobId,
    slots: u64,
) -> Result<(), abi::status::Status> {
    let mut held = Some(super::pagers::swap_attach_map(job, slots)?);
    // (the caller's `HT` held from the handles' lookup to the area's making (OMM3): no thread of the caller closes the scope job's handle or the window's
    // meanwhile, so the job the area is scoped to and the window VMO are the ones the handles named, not a later job in the same slot)
    let r = call_section(cx, (true, Sp::None), |c| {
        let ksys::CallCtx {
            objs, handles, mem, ..
        } = c;
        let caller = pager_caller(objs, *handles)?;
        let at = ksys::swap::swap_attach_check(caller, &mut **mem, a)?;
        mem.end();
        // (OMM1: the area is made in its pager's body under its `OBJ` (after `HT` in the order))
        super::pagers::swap_attach_finish(at, &mut held)
    });
    // (a map the attach did not take is dropped here, a few blocks at a time, and its bytes given back)
    super::pagers::swap_attach_unmade(held);
    r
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
    // (the waits the answer ends may step a read request, which waits for a walk's fence)
    let _ = cx.park();
    // (OMM1: the answer under the area's `OBJ` (the page's family under it), the waits ended and the area flushed after it; no `OBJ0`)
    super::pagers::swap_answer(pager, idx, status).map_err(|e| (e, None, None))?;
    Ok((None, None))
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

/// The user registers of a stopped thread, in the GENERAL layout, into `out`: its starting image if it has not run, else its saved frame. False when
/// there is neither. (Written in place: a register image is a quarter of a KiB, and a frame holds one copy of it, not one per path: KT13.)
#[inline(never)]
fn general_into(tid: Tid, frame: Option<*mut crate::trap::TrapFrame>, out: &mut [u64; 32]) -> bool {
    // (the starting image, or a write the thread has not applied yet, which is what it will have; else the saved frame: all read under the thread's lock,
    // with "stopped" checked again in the same hold, so a resume (which takes that lock) cannot land between the check and the read, TTB3)
    super::shared()
        .with_thread(tid, |t| {
            if let Some(image) = t.initial_regs.as_deref() {
                *out = *image;
                return true;
            }
            if let Some(g) = t.pending_regs().and_then(|p| p.general.as_deref()) {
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
            // is its saved registers, and it is mapped for the whole hold: `with_thread` answers only for a thread that has not ended, and a thread ends (under
            // this lock) before its stack is freed. The hold keeps the thread in its stop: a resume takes the same lock. A stopped thread writes nothing to
            // the frame: it raised SUSPENDED itself, parked at its return with its reply written, or held at a wait's head with none written yet.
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
    // (no `OBJ0`, OLF2: the target is resolved with no lock, its registers are read and written under its own `THREAD`, and the user buffer is copied
    // under the caller's `AS` with no thread lock held)
    let Some(me) = super::own_pid() else {
        return bad(Status::BadState);
    };
    let target = state_target(me, a[0], write);
    let tid = match target {
        Ok(tid) => tid,
        Err(e) => return bad(e),
    };
    if write {
        state_write(me, tid, kind, buf, len as usize)
    } else {
        state_read(me, tid, kind, buf)
    }
}

/// The thread a state call may act on (`ksys::thread_state_target`), in an epoch read section with interrupts off (the caller's process and table, and
/// the target's record). A frame of its own (KT13).
#[inline(never)]
fn state_target(me: u64, h: u64, write: bool) -> Result<Tid, Status> {
    irq::off(|| {
        let _pin = klock::kdomain::pin();
        ksys::thread_state_target(super::shared(), me, thread::current(), h, write)
            .map(|(tid, _)| tid)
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

/// The bytes of one piece of a vector state on the kernel's stack: the header and the registers of a machine with `vlenb` up to 16 in one (a wider one
/// is moved in several).
const VEC_PIECE: usize = 32 + 32 * 16;

#[inline(never)]
fn state_write(me: u64, tid: Tid, kind: u64, buf: u64, len: usize) -> Reply {
    use abi::thread_state as ts;
    // (the bytes are copied to the stack first, so the memory locks are held for the copy only; nothing is allocated: the call is never refused
    // for memory, WN8)
    // A thread that has not run is written through its starting image. One that has is parked at the return to user mode holding a `&mut` to its
    // own frame, so nobody else writes the frame: the write is left for it (`pending_regs`) and it applies it itself when it wakes.
    // (P16, TTB3: the check that the thread is stopped and parked, the write, and the flag are one hold of the target's lock: `thread_resume` and the thread's own
    // unpark take the same lock, so the thread cannot run between them. The register state is paid for with the thread, T388)
    let r = match kind {
        ts::GENERAL => write_general(me, tid, buf),
        ts::FP => write_fp_state(me, tid, buf),
        _ => write_vec_state(me, tid, buf, len),
    };
    match r {
        Ok(()) => Ok((None, None)),
        Err(e) => bad(e),
    }
}

/// Bytes of `thread_write_state`'s buffer copied into `dst`, under the caller's address-space lock and the memory locks.
#[inline(never)]
fn copy_state_in(me: u64, buf: u64, dst: &mut [u8]) -> Result<(), Status> {
    let mut own = AsLocks::one(super::shared(), me);
    if !own.holds(me) {
        return Err(Status::BadState);
    }
    let mut mem = crate::vmofam::Session::call();
    kcore::usercopy::copy_from_user_into_in(&mut *own, &mut mem, buf, dst)
}

/// The write's check (P16, `UThread::registers_writable`), under the target's lock.
fn writable(t: &ksys::Locked<'_>) -> Result<(), Status> {
    if t.registers_writable() {
        Ok(())
    } else {
        Err(Status::BadState)
    }
}

/// A GENERAL write: into the starting image of a thread that has not run, else left for the thread to apply (`pending_regs`).
/// (the words are decoded where they go, not into a copy on the stack first: KT13)
#[inline(never)]
fn write_general(me: u64, tid: Tid, buf: u64) -> Result<(), Status> {
    let mut data = [0u8; abi::thread_state::GENERAL_WORDS * 8];
    copy_state_in(me, buf, &mut data)?;
    // the pc (word 31) is a user address, on a 2-byte boundary
    let pc = data
        .get(31 * 8..32 * 8)
        .and_then(|b| <[u8; 8]>::try_from(b).ok())
        .map_or(0, u64::from_le_bytes);
    if !(abi::user::BASE..abi::user::TOP).contains(&pc) || pc & 1 != 0 {
        return Err(Status::InvalidArgs);
    }
    super::shared()
        .with_thread(tid, |t| {
            writable(t)?;
            if let Some(image) = t.initial_regs.as_deref_mut() {
                le_into(&data, image);
            } else {
                le_into(&data, t.pending_general()?);
            }
            Ok(())
        })
        .unwrap_or(Err(Status::BadState))
}

/// An FP write, all under the target's lock.
#[inline(never)]
fn write_fp_state(me: u64, tid: Tid, buf: u64) -> Result<(), Status> {
    let mut data = [0u8; crate::fp::FP_STATE_LEN];
    copy_state_in(me, buf, &mut data)?;
    let g: [u64; 33] = le_array(&data);
    super::shared()
        .with_thread(tid, |t| {
            writable(t)?;
            if !crate::fp::write_fp(t, tid, &g) {
                return Err(Status::NoMemory);
            }
            if t.initial_regs.is_none() {
                t.pending_regs_entry().fp = true;
            }
            Ok(())
        })
        .unwrap_or(Err(Status::BadState))
}

/// A VECTOR write, piece by piece (one piece up to `vlenb` 16). With more than one, the whole buffer is read once first, so that a buffer that is
/// not there writes nothing; a thread resumed by another holder between two pieces is BAD_STATE with the earlier ones written.
#[inline(never)]
fn write_vec_state(me: u64, tid: Tid, buf: u64, len: usize) -> Result<(), Status> {
    if len > VEC_PIECE {
        for at in (0..len).step_by(VEC_PIECE) {
            write_vec_piece(me, tid, buf, (at, len), false)?;
        }
    }
    for at in (0..len).step_by(VEC_PIECE) {
        write_vec_piece(me, tid, buf, (at, len), true)?;
    }
    Ok(())
}

/// The piece at `at` of a VECTOR write of `len` bytes: copied in, and with `apply` written to the thread (a frame of its own: KT13).
#[inline(never)]
fn write_vec_piece(
    me: u64,
    tid: Tid,
    buf: u64,
    (at, len): (usize, usize),
    apply: bool,
) -> Result<(), Status> {
    let mut room = [0u8; VEC_PIECE];
    let n = VEC_PIECE.min(len.saturating_sub(at));
    let piece = room.get_mut(..n).ok_or(Status::InvalidArgs)?;
    copy_state_in(me, buf.saturating_add(at as u64), piece)?;
    if !apply {
        return Ok(());
    }
    super::shared()
        .with_thread(tid, |t| {
            writable(t)?;
            if !crate::fp::write_vec(t, tid, at, piece) {
                return Err(Status::NoMemory);
            }
            if t.initial_regs.is_none() {
                t.pending_regs_entry().vec = true;
            }
            Ok(())
        })
        .unwrap_or(Err(Status::BadState))
}

#[inline(never)]
fn state_read(me: u64, tid: Tid, kind: u64, buf: u64) -> Reply {
    use abi::thread_state as ts;
    let r = match kind {
        ts::GENERAL => read_general(me, tid, buf),
        ts::FP => read_fp_state(me, tid, buf),
        _ => read_vec_state(me, tid, buf),
    };
    match r {
        Ok(()) => Ok((None, None)),
        Err(e) => bad(e),
    }
}

/// A read's check: the target is still stopped, under its lock.
fn readable(t: &ksys::Locked<'_>) -> Result<(), Status> {
    if t.registers_readable() {
        Ok(())
    } else {
        Err(Status::BadState)
    }
}

/// A stopped thread's GENERAL registers, read into the stack and copied out (nothing is allocated, here or in the two below: WN8).
#[inline(never)]
fn read_general(me: u64, tid: Tid, buf: u64) -> Result<(), Status> {
    let mut out = [0u8; abi::thread_state::GENERAL_WORDS * 8];
    if !general_bytes(tid, &mut out) {
        return Err(Status::BadState);
    }
    copy_state_out(me, buf, &out)
}

/// `general_into` as the layout's bytes (a frame of its own: KT13).
#[inline(never)]
fn general_bytes(tid: Tid, out: &mut [u8; abi::thread_state::GENERAL_WORDS * 8]) -> bool {
    let mut g = [0u64; 32];
    // (looked up before the thread's lock; the frame is read only while that lock shows a live, stopped thread: a thread that ends takes it first, so its
    // stack is there)
    if !general_into(tid, thread::user_frame_ptr(tid), &mut g) {
        return false;
    }
    words_le(&g, out);
    true
}

/// `words` as little-endian bytes into `out`.
#[inline(never)]
fn words_le(words: &[u64], out: &mut [u8]) {
    for (o, w) in out.as_chunks_mut::<8>().0.iter_mut().zip(words) {
        *o = w.to_le_bytes();
    }
}

/// A thread's FP registers.
#[inline(never)]
fn read_fp_state(me: u64, tid: Tid, buf: u64) -> Result<(), Status> {
    let mut out = [0u8; crate::fp::FP_STATE_LEN];
    super::shared()
        .with_thread(tid, |t| {
            readable(t).map(|()| crate::fp::read_fp(t, &mut out))
        })
        .unwrap_or(Err(Status::BadState))?;
    copy_state_out(me, buf, &out)
}

/// A thread's vector registers, piece by piece.
#[inline(never)]
fn read_vec_state(me: u64, tid: Tid, buf: u64) -> Result<(), Status> {
    let len = crate::fp::vec_state_len();
    for at in (0..len).step_by(VEC_PIECE) {
        read_vec_piece(me, tid, buf, (at, len))?;
    }
    Ok(())
}

/// The piece at `at` of a VECTOR read of `len` bytes (a frame of its own: KT13).
#[inline(never)]
fn read_vec_piece(me: u64, tid: Tid, buf: u64, (at, len): (usize, usize)) -> Result<(), Status> {
    let mut room = [0u8; VEC_PIECE];
    let n = VEC_PIECE.min(len.saturating_sub(at));
    let piece = room.get_mut(..n).ok_or(Status::InvalidArgs)?;
    super::shared()
        .with_thread(tid, |t| {
            readable(t).map(|()| crate::fp::read_vec(t, at, piece))
        })
        .unwrap_or(Err(Status::BadState))?;
    copy_state_out(me, buf.saturating_add(at as u64), piece)
}

/// Bytes of `thread_read_state`'s answer copied to the caller's buffer, under its address-space lock and the memory locks.
#[inline(never)]
fn copy_state_out(me: u64, buf: u64, bytes: &[u8]) -> Result<(), Status> {
    let mut own = AsLocks::one(super::shared(), me);
    if !own.holds(me) {
        return Err(Status::BadState);
    }
    let mut mem = crate::vmofam::Session::call();
    kcore::usercopy::copy_to_user_in(&mut *own, &mut mem, buf, bytes)
}

// ---- jobs (S4.5, OD56-OD58) ----

/// The priority a thread created by the calling thread inherits: the caller's own base if it is a user thread, else
/// the default (10).
pub(super) fn creator_prio(s: &ksys::Shared) -> u8 {
    let me = thread::current();
    if s.pid_of(me).is_some() {
        thread::priority_of(me).unwrap_or(10)
    } else {
        10
    }
}

/// Where a new process's `thread_spawn` stacks start looking for a gap (HD2): a random page in the lower half of the stack arena (first fit from its
/// base when the kernel does not randomise).
#[allow(clippy::arithmetic_side_effects)] // INVARIANT: the draw is below half the arena's pages, so the sum stays inside the arena
pub(super) fn random_stack_hint() -> u64 {
    let half = (abi::user::STACK_ARENA_END - abi::user::STACK_ARENA_BASE) / 4096 / 2;
    abi::user::STACK_ARENA_BASE + crate::entropy::placement_below(half) * 4096
}
