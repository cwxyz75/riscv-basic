//! A user thread's life: its first code, ending a process, the kernel's own probes of kill, stop and interrupt.

use super::proccalls::pinned;
use super::*;
use kcore::sched2::MS;

pub(super) fn user_thread_main(_arg: usize) {
    let top = thread::current_stack_top();
    // Interrupts stay off from here until `enter_user` is in U-mode: a kill that arrives in between would otherwise be seen only at the next trap,
    // after user code had run. No `OBJ0` (OLF3): the thread's start is in its own record, its process's marks are atomics, and a mark made after the
    // publication below kicks this hart.
    let _ = irq::save_and_disable();
    let (ts, killed) = take_start();
    // Killed before it ever ran: it never runs user code. It leaves as a kill met at a trap does, with interrupts off: `leave` restores the state it
    // finds, and a teardown this thread makes, as its process's last, must not be preempted (T428).
    if let Some(code) = killed {
        leave(code, true);
    }
    // (the return to user mode is a defined point for a switch a wake asked for, X7: taken before the look, so that there is no switch point between the
    // publication and the jump)
    thread::preempt_point();
    // A thread created in a stopped process waits here: it runs no user code before `process_resume` (or dies with the process). This publishes the
    // process and its space on this hart before it looks, and returns with no switch point since (OLF2).
    park_while_stopped();
    // The address space's token is taken last, here, with interrupts off and nothing that can sleep or switch between this and `enter_user`: a tag
    // taken earlier could be stale by now (the thread may have slept in a stopped process or been moved to another hart after a generation turned),
    // and the hart's generation flush belongs to the hart that enters (L18).
    let token = enter_token(ts.pid);
    crate::percpu::this()
        .active_aspace
        .store(token, Ordering::SeqCst);
    // (a thread's first trap takes the full path, which looks at everything again: its first fault or call is not a quiet one)
    crate::percpu::this()
        .attention_seen
        .store(0, Ordering::SeqCst);
    // (EX1) the image the thread starts from (the spawner's or an earlier `thread_write_state`'s, or the one made at registration), with its FP and
    // vector state loaded if a write gave it any, in this hart's entry frame
    let entry_frame = entry_frame_of(&ts);
    user_mode_entered();
    // SAFETY: the contract of `enter_user_frame`: `entry_frame` is this hart's static entry frame (it does not overlap the stack), `token` was taken
    // above with interrupts off and no switch point after it, and names the live root of this thread's own process (upper half the kernel's: the
    // process is not torn down while one of its threads runs), `top` is the top of this thread's own kernel stack and no lock is held; the call
    // switches to that space and drops to U-mode with the image, and never returns (T242).
    unsafe { crate::arch::enter_user_frame(entry_frame, token, top) }
}

/// The new thread's start (taken out of its own record, where the spawner put it before the record was in the table: OLF1, P6) and the kill mark of its
/// process, with its job's CPU account and its priority clamp set (each step of `user_thread_main` a frame of its own: KT13).
#[allow(clippy::expect_used)]
// INVARIANT: the start was written into the record before the spawn made the thread runnable, and the process of a running thread exists
#[inline(never)]
fn take_start() -> (ksys::ThreadStart, Option<i32>) {
    let tid = thread::current();
    let ts = super::shared()
        .with_thread(tid, |t| t.start.take())
        .flatten()
        .expect("a thread start in the record");
    let (job, killed) = with_process(ts.pid, |p| {
        // (OLF1: the spawner holds the process's `PROC` over the spawn and the registration of this thread (its place in the process's set, the room
        // for its exceptions): this take waits for it, so the thread does nothing its registration has not been made for)
        drop(p.lock());
        (p.job, p.killed())
    })
    .expect("a process lives while one of its threads does");
    // (its CPU time is charged to its process's job from its first slice on: SCHED-SMP-SPEC 4.10)
    thread::set_job(tid, thread::job_sched().tag(job.index()));
    // A spawner that read the job's maximum before it was lowered, and published the thread after `clamp_and_cap` walked, has not been clamped:
    // clamp it now (PR1; review of task 8; P28)
    cap_new_thread(tid, job);
    (ts, killed)
}

/// A new thread held to its job's maximum: capped against (maximum, generation) read under the job's lock, and looked at again if the generation
/// moved while it was (P28). A frame of its own (KT13).
#[inline(never)]
fn cap_new_thread(tid: Tid, job: kcore::job::JobId) {
    let read = || kmem::jobs().jobs().max_prio_gen(job).unwrap_or((63, 0));
    let (mut max, mut gen) = read();
    loop {
        if thread::priority_of(tid).is_some_and(|now| now > max) {
            thread::set_priority(tid, max);
        }
        let (now_max, now_gen) = read();
        if now_gen == gen {
            break;
        }
        (max, gen) = (now_max, now_gen);
    }
}

/// The address-space token the thread enters user mode with, its process's library range published for this hart's lock-free paths (the space and the
/// handle table were published by `park_while_stopped`'s last pass).
#[allow(clippy::expect_used)] // INVARIANT: the process of a running thread exists
#[inline(never)]
fn enter_token(pid: u64) -> u64 {
    with_process(pid, |p| {
        let lib = p.libsys();
        crate::percpu::this()
            .cur_lib_start
            .store(lib.text_start, Ordering::Relaxed);
        crate::percpu::this()
            .cur_lib_end
            .store(lib.text_end, Ordering::Relaxed);
        install_token_of(&super::shared().asids, p)
    })
    .expect("a process lives while one of its threads does")
}

/// This hart's entry frame, written with the image the thread starts from (the spawner's or an earlier `thread_write_state`'s, or the one made at
/// registration), with its FP and vector state loaded if a write gave it any (EX1).
#[inline(never)]
fn entry_frame_of(ts: &ksys::ThreadStart) -> *const crate::trap::TrapFrame {
    let hart = crate::percpu::this().index.load(Ordering::Relaxed);
    // SAFETY: the pointer is to this hart's one element, made without a reference to the array (the others' elements may be read by their harts
    // meanwhile: a hart reads its own in `enter_user_frame`, after it dropped the lock), and the hart index is below the table's length (one element per hart). This hart alone writes it:
    // interrupts are off, the hart index was read after the last switch point of this thread, and the element is read
    // again only by this hart's own `enter_user_frame` (T242), so this is the one reference to it while it lives. (Written in place, not built on the
    // stack and copied: KT13.)
    let slot = unsafe { &mut *ENTRY_FRAMES.get(hart).0.get() };
    load_image(ts, slot);
    crate::fp::mark_present(thread::current(), slot);
    crate::fp::return_to_user(slot);
    slot as *const crate::trap::TrapFrame
}

/// `slot` loaded with the image the thread starts from; the image's box is kept for a pending GENERAL write, so that none allocates one (WN8).
/// A frame of its own (KT13).
#[inline(never)]
fn load_image(ts: &ksys::ThreadStart, slot: &mut crate::trap::TrapFrame) {
    // (the thread's own part, its own lock: no object lock, TTB3)
    let written = thread::own_part().and_then(|p| p.lock().initial_regs.take());
    let made;
    let image: &[u64; 32] = match &written {
        Some(image) => image,
        None => {
            made = start_image(ts);
            &made
        }
    };
    *slot = crate::trap::TrapFrame::from_general(image);
    keep_image(written);
}

/// The starting image's box kept by the calling thread (`UThread::regs_spare`). A frame of its own (KT13).
#[inline(never)]
fn keep_image(image: Option<kcore::fbox::FBox<[u64; 32]>>) {
    if let (Some(image), Some(part)) = (image, thread::own_part()) {
        part.lock().regs_spare = Some(image);
    }
}

/// The registers a thread starts from when no image was written for it: its entry, stack, arguments and thread pointer.
#[allow(clippy::indexing_slicing)] // INVARIANT: a general image has 32 words
#[inline(never)]
fn start_image(ts: &ksys::ThreadStart) -> [u64; 32] {
    let mut regs = ksys::initial_general(
        ts.entry,
        ts.sp,
        ts.arg,
        ts.tp,
        if ts.spawned { thread::current() } else { 0 },
    );
    regs[11] = ts.a2;
    regs
}

/// A hart's frame for the drop to user mode: the register image a new thread starts from is built here (not on the stack the assembly then
/// copies it onto), used by this hart alone with interrupts off between the fill and the jump.
struct EntryFrame(core::cell::UnsafeCell<crate::trap::TrapFrame>);
// SAFETY: each hart touches only its own element, with interrupts off.
unsafe impl Sync for EntryFrame {}
/// One per hart: a table sized at boot from the device tree (OD279).
static ENTRY_FRAMES: crate::percpu::Table<EntryFrame> = crate::percpu::Table::new(
    EntryFrame(core::cell::UnsafeCell::new(crate::trap::TrapFrame::ZERO)),
    || EntryFrame(core::cell::UnsafeCell::new(crate::trap::TrapFrame::ZERO)),
);

/// Size the per-hart entry frames (OD279).
pub fn size_for(harts: usize) {
    ENTRY_FRAMES.init(harts);
}

/// Wait for a process's thread to finish, tear the process down, and return its exit code.
pub fn finish(pid: u64, tid: Tid) -> i32 {
    thread::join(tid);
    // Other threads of the process may outlive the first one.
    while with_process(pid, |p| p.threads_alive()).unwrap_or(0) > 0 {
        thread::sleep_ns(MS);
    }
    teardown(pid)
}

/// Take a process apart: close its handle table, sweep what nothing can reach any more,
/// free its address space and memory, credit its job, mark its process object TERMINATED (last: T308, so a waiter on it reads a job whose
/// credits for the process are all done), and wake everything that was waiting on any of that. Returns its exit code. No `OBJ0` (OLF3): each step
/// is a section of its own (`call::with_section`), and the process is this thread's alone once it has left the table. Run by the dying process's
/// last thread, by `finish`, or by the teardown worker (a process that never ran); it first switches to the kernel page table, whose upper half
/// every process shares.
pub(crate) fn teardown(pid: u64) -> i32 {
    teardown_as(pid, None)
}

/// [`teardown`], by the process's last thread when `leaving` is it: its charge goes back and its object is TERMINATED in the stretch that announces the
/// process's end, and interrupts stay off from there to its `thread::exit` (HR2).
fn teardown_as(pid: u64, leaving: Option<&Leaving>) -> i32 {
    // (T428: a thread that ends its own process keeps interrupts off but in its windows, so it cannot be preempted and moved between a retire into one
    // hart's epoch bag and the drain of it, `drain_epoch_bag`)
    debug_assert!(
        leaving.is_none() || !irq::enabled(),
        "a process's last thread tears it down with interrupts on"
    );
    // Back to the kernel's own page table before the process's root is freed.
    kmem::use_kernel_table();
    let Some(process) = teardown_take(pid) else {
        // Another killer got here first (two kills of a never-started process can race): it
        // does the teardown. (A process whose last thread is ending it has no other: a process that never ran has the teardown worker, and `finish`
        // tears down only what is not detached.)
        debug_assert!(
            leaving.is_none(),
            "another teardown took a process whose last thread is ending it"
        );
        if let Some(m) = leaving {
            irq::save_and_disable();
            super::call::with_section(|s| thread_over(s, m));
        }
        return i32::MIN;
    };
    // (KLIM8: the process holds its address-space cell until `teardown_memory` gives it back, so the cell's index is its slot in the tables of the
    // processes on their way out)
    let index = process.aspace.index();
    dying::note(index, pid, dying::Stage::Taken);
    // A process that vanished without a recorded code is not mistaken for `exit(-1)`.
    let code = process.exit_code().or(process.killed()).unwrap_or(i32::MIN);
    let (obj, job) = (process.obj(), process.job);
    crate::chaos::point(crate::chaos::Point::Teardown);
    teardown_objects(&process);
    // (IOMMU6, IOMMU-SPEC 10.2) the device domains whose last handle was the process's are quarantined now, before its memory goes: the cleanup begins each
    // destruction (step 1: the device is blocked at once, its mappings' holds keep the VMOs' pages); the device worker ends it (ODV1)
    crate::chaos::point(crate::chaos::Point::Teardown);
    dying::note(index, pid, dying::Stage::Iommu);
    super::wake::pay_dying();
    dying::note(index, pid, dying::Stage::Memory);
    teardown_memory(pid, process); // (ends the record of the process, `dying::done`, before the cell goes back)
                                   // (the handle directory's blocks were retired just now, after the last payment: they go back before TERMINATED is raised)
    let left = super::drain_epoch_bag();
    irq::window();
    #[cfg(debug_assertions)]
    crate::ledger::debug_check();
    kmem::flush_tlb();
    if let Some(m) = leaving {
        // (what the drain and the memory left to pay is paid first, charged)
        notify();
        irq::save_and_disable();
        teardown_end(obj, code, job, Some(m), left);
    } else {
        teardown_end(obj, code, job, None, left);
        notify(); // peers of what this process held now see PEER_CLOSED; waiters see TERMINATED
    }
    code
}

/// The process is over (T308, `SYSCALLS.md`: "TERMINATED only after the last of its threads has gone and its memory is freed"): every credit of its
/// teardown is done (`teardown_credits`, the dying-VMO drain before it, the cleanup of the objects its handles held before that), so its object
/// raises TERMINATED now, the objects of its job and its ancestors bring NO_PROCESSES up to date, and the kernel's waiter for teardowns (the
/// boot thread after init) is woken.
/// The process's own count is credited here, last, with the release of its use of the job, then the signals of the job's line are synced, TERMINATED
/// raised, and the process's count in its job's `direct` let go (JBO1, `ksys::process_left_job`): the job's object holds a use of its record while the
/// process is counted, so the sync reads a live record and live objects, and the signal never rises before what the process was charged is back.
#[inline(never)]
fn teardown_end(
    obj: Option<kcore::object::ObjId>,
    code: i32,
    job: kcore::job::JobId,
    last: Option<&Leaving>,
    left: u64,
) {
    // (what the teardown's drain left in the bag it drained, `debug_stat` 460)
    LEFT_AT_END.store(left, Ordering::Relaxed);
    super::call::with_section(|s| {
        if let Some(m) = last {
            thread_over(s, m);
        }
        // (the ledger's gate for each step alone, OSP4 part 2: the job's signals take its object, and OBJ comes before the ledger's gate; the count the
        // signals are brought up to date from is read under each object's own lock)
        ksys::process_left_job(&mut s.objs(), &mut kmem::lazy_jobs(), job, |objs| {
            if let Some(obj) = obj {
                ipc::process_mark_terminated(objs, obj, code);
            }
        });
    });
    // (KLIM1: the release of the process's use of its job may have freed the job's record, whose slot waits for the collector's unlink: no payment follows here)
    if super::collector::unlinks_pending() {
        super::collector::kick();
    }
    teardown_settled();
}

/// The kernel thread waiting in `wait_for_teardowns` (0: none). One waiter at a time: the boot thread after init.
static TEARDOWN_WAITER: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);

/// A teardown's last credit is done: wake the waiter, if any (its condition is looked at again once it is awake).
fn teardown_settled() {
    let t = TEARDOWN_WAITER.load(Ordering::SeqCst);
    if t != 0 {
        super::wake::wake_id(t);
    }
}

/// Wait until `done()` holds, looked at again after each teardown's last credit (T308: an event, not a poll), or until `deadline` (nanoseconds on
/// `thread::now_ns`'s clock). The waiter is named **before** the first look, and the sleep is prepared before each (`wait_prepared`), so a teardown
/// that ends between the look and the sleep is not missed (OLF3: no lock orders the two). Returns whether `done()` held. For one kernel thread at a
/// time (the boot thread's wait after init).
#[cfg(any(not(feature = "release"), feature = "release-suite"))] // (the leak checks of `user_tests`)
pub fn wait_for_teardowns(done: impl FnMut() -> bool, deadline: u64) -> bool {
    TEARDOWN_WAITER.store(thread::current(), Ordering::SeqCst);
    let held = thread::wait_prepared(done, || thread::Registered::Yes, deadline);
    TEARDOWN_WAITER.store(0, Ordering::SeqCst);
    held
}

// (the three steps of `teardown` are functions of their own, never merged into one frame: the optimised kernel's stack budget, KT13, T173)

/// The timers on a CPU clock whose subject has ended fire (OF2); a frame of its own, for the batch they are collected in (KT13).
#[inline(never)]
fn cpu_subject_gone(objs: &mut kcore::ipc::Kobjs, subject: kcore::timer::Subject) {
    // (a subject can have as many timers as its job's memory pays for: a preemption point between the batches of 16, KW1)
    ipc::cpu_subject_gone_with(objs, subject, &mut |objs| {
        // (the batch's wakes before the preemption point: an answer's chain crosses none)
        if let Some(reg) = super::registry() {
            super::call::wake_threads(reg, objs.answer());
        }
        crate::irq::window();
        true
    });
}

/// The set of the live threads of a process that left the table, moved out from under its `PROC` (a frame of its own: KT13).
#[inline(never)]
fn take_tids(p: &Process) -> kcore::fmap::FSet<Tid> {
    core::mem::take(&mut p.lock().live_tids)
}

/// The kernel's ends a torn-down process still holds, taken (a frame of its own: KT13).
#[inline(never)]
fn take_ends(p: &Process) -> (Option<Handle>, Option<Handle>) {
    let mut g = p.lock();
    (g.kernel_end.take(), g.exc_channel.take())
}

/// The threads that end with the process: their CPU time goes to their objects and the process's total (AB6), their timers fire (OF2), and the
/// process's clock record is free for another process. A frame of its own (KT13).
#[inline(never)]
fn end_threads(s: &mut ksys::ProcCx<'_>, p: &Process) {
    // (the set is taken out whole, moved, not copied: the process is out of the table, and nothing else reaches the set)
    let tids = take_tids(p);
    for tid in tids.iter() {
        // (the register state records of a thread that never ran, spare or written by a debugger, are freed; a thread that ran dropped its own on its way out; the job gets the state back with the thread, `credit_thread`)
        crate::fp::thread_gone(*tid);
        // (its exception room goes back to its job: T257)
        let tobj = s
            .unregister_thread(*tid, &mut kmem::lazy_jobs())
            .and_then(|t| t.obj);
        ipc::thread_cpu_final(&mut s.objs(), tobj, p.obj(), thread::cpu_ns(*tid));
        // (OF2: a timer on the thread's CPU clock fires once, whether or not its deadline was reached, and is disarmed)
        cpu_subject_gone(&mut s.objs(), kcore::timer::Subject::Thread(*tid));
        if let Some(o) = tobj {
            ipc::thread_set_gone(&mut s.objs(), o);
        }
        s.clocks.thread_ended(p.clock);
    }
    end_clock(s, p);
}

/// The process's CPU clock at its end: the total kept in its object, its timers fired, the record freed. A frame of its own (KT13).
#[inline(never)]
fn end_clock(s: &mut ksys::ProcCx<'_>, p: &Process) {
    // (the process object keeps the clock's total once the record is gone: the PROCESS topic does not step back)
    if let (Some(o), Some(total)) = (p.obj(), s.clocks.accrued(p.clock)) {
        ipc::process_cpu_floor(&mut s.objs(), o, total);
    }
    // (and the process's own: its threads are all gone, no more CPU time can pass)
    cpu_subject_gone(&mut s.objs(), kcore::timer::Subject::Process(p.clock));
    s.clocks.free(p.clock);
    // (the object lives on until the teardown ends, and the slot may be handed out again meanwhile: its tag must not name the new use)
    if let Some(o) = p.obj() {
        ipc::process_set_clock(&mut s.objs(), o, kcore::cpuclock::RELEASED);
    }
}

/// A process that never ran says so on its object before its record goes: the PROCESS topic reads the one or the other (OLF1). A frame of its own (KT13).
#[inline(never)]
fn note_never_ran(s: &mut ksys::ProcCx<'_>, pid: u64) {
    if let Some((obj, 0)) = s
        .shared
        .procs
        .get(&pid)
        .and_then(|p| p.obj().map(|o| (o, p.entry())))
    {
        ipc::process_set_never_ran(&mut s.objs(), obj);
    }
}

/// The record of process `pid` leaves the table, `Dead`, with its threads' accounts done (`None`: another teardown had it first). One section with
/// interrupts off: the frame ledger's audit, which stops the harts where they take interrupts, never sees the process out of the table and not yet
/// counted as dying.
#[inline(never)]
pub(super) fn teardown_take(pid: u64) -> Option<ksys::RemovedProc> {
    super::call::with_section(|s| {
        // (OLF1: `Dead` under the process's `PROC`, so a spawn that holds it has finished and one that takes it after is refused; then out of the
        // table. The pin is for the look: the record may be removed by another teardown of it)
        {
            let _pin = klock::kdomain::pin();
            if let Some(p) = s.shared.procs.get(&pid) {
                let _g = p.lock();
                p.aspace.life().teardown();
            }
            note_never_ran(s, pid);
        }
        // (the process's own set of live threads says which entries go: no walk of every thread in the system, T191)
        let process = s.shared.procs.remove(&pid);
        if let Some(p) = process.as_ref() {
            // (the record has left the table: its unit of the process backstop goes back)
            s.shared.release_process();
            // (it is no longer one of its job's processes, so no `job_kill` or exception channel looks at it; it still holds its use of the job until
            // `teardown_end`, so the chain is whole: T335 F)
            kmem::ledger().remove_member(p.job, pid);
            // (the frame ledger counts it until its job is credited: T294)
            // (the root and the tables of its regions: exactly what was charged, T297. Nothing changes them now: the process is out of the table, and a
            // touch builds no table)
            let (charge, regions) = {
                let held = klock::aslock::AsCell::hold(&p.aspace);
                let a = held.get();
                (a.table_pages().saturating_add(1), a.regions_paid())
            };
            crate::ledger::dying_begin(p.aspace.index(), pid, p.aspace.root(), (charge, regions));
            if p.threads_alive() != 0 {
                thread::charge_running(); // (the threads that end with the process may be running on any hart)
            }
            end_threads(s, p);
        }
        // (nobody of this process sleeps on a futex now or later: each thread unlinks its own node on its way out of its call, killed or not, and a record is never
        // freed while its node is linked; NR10 has no process-wide sweep and no index of the buckets a process sleeps in)
        process
    })
}

/// The handles one slice of a teardown closes (T206: SCHED-SMP-SPEC X4, no section proportional to what the process held; B1: a handle costs 2 to 6 thousand
/// instructions to close, TEST-TOOLS.md). No more than the section answer has room for removed-handle notes (K22).
const TEARDOWN_HANDLES: usize = 32;
const _: () = assert!(TEARDOWN_HANDLES <= kcore::observe::SECTION_GONE);

/// `drain_slice`'s last step, once the table is empty: the kernel's ends of a torn-down process are closed. A frame of its own (KT13).
#[inline(never)]
fn close_ends(s: &mut ksys::ProcCx<'_>, process: &Process) {
    let (kernel_end, exc_channel) = take_ends(process);
    if let Some(end) = kernel_end {
        close_kernel(s, end);
    }
    // (a process the loader started: the kernel's hold on its object is let go; the object stays while another holds a handle to it, as
    // for a process whose creator has closed its handle: OD158 (5))
    if let Some(h) = process
        .obj()
        .and_then(|o| ipc::process_take_kernel_hold(&mut s.objs(), o))
    {
        close_kernel(s, h);
    }
    if let Some(end) = exc_channel {
        close_kernel(s, end);
    }
}

/// Close handle `h` of the kernel's own table, a long cleanup left to the payer (a frame of its own: KT13).
#[inline(never)]
fn close_kernel(s: &mut ksys::ProcCx<'_>, h: Handle) {
    let _ = s.shared.ktable.lock().close_bounded(&mut s.objs(), h);
}

/// One slice of `teardown_objects`'s drain, in its own frame: the removed-handle notes of the slice are on this frame (K22, `TEARDOWN_HANDLES` of them), and it is gone
/// before the slice's payment (`pay_dying`, whose chain is the deepest a thread's end takes), so the notes' room is not under it (KT13: the stack budget).
/// `Some(mark)` when the table is drained, with the sweep number read in the section that finished it.
#[inline(never)]
fn drain_slice(process: &Process) -> Option<u64> {
    let done = super::call::with_section(|s| {
        // (this slice's own `HT`: the table is locked for the slice alone, a handle another hart makes in it meanwhile shades its object: SW1)
        // (no more handles than there is room to note: a section made with the heap refusing has less than a whole slice's)
        let budget = s.sec.note_room().clamp(1, TEARDOWN_HANDLES);
        process.handles.lock().drain_some(&mut s.objs(), budget)
    });
    if !done {
        return None;
    }
    // (the kernel's ends in a section of their own, HR2: their notes have no room beside a whole slice's in what a thread is charged for)
    Some(super::call::with_section(|s| {
        close_ends(s, process);
        s.objs().sweep_epoch()
    }))
}

/// The preemption points between two slices of a teardown's handle drain since boot (`debug_stat` 379, OLF3: a teardown is not the call that asked for
/// it, so a test of its slicing cannot read them off a call; on the teardown worker, which runs with interrupts on, `irq::window` counts none).
pub(super) static DRAIN_POINTS: core::sync::atomic::AtomicU64 =
    core::sync::atomic::AtomicU64::new(0);

#[inline(never)]
pub(super) fn teardown_objects(process: &Process) {
    // (T297 fixer, soak 2026-11-30: a process that never started, with no handle and no end of a kernel channel, drops no reference by ending, so it can
    // leave nothing unreachable for the sweep to collect, and a process of that kind costs no pass over every live object: a program that makes processes
    // it never starts, up to its job's limit, had each one of them end only after its own sweep, some nine milliseconds apiece, and the job's charge for
    // the program, which is credited last, came back that much later)
    // (never started: no start wrote an entry; its state is `Dead` by now whichever way it got here)
    let leaves_nothing = process.entry() == 0
        && process.handles.with_table(|t| t.is_empty())
        && {
            let g = process.lock();
            g.kernel_end.is_none() && g.exc_channel.is_none()
        }
        && process.threads_alive() == 0;
    // 1. the handles, a slice at a time: each slice is its own section, so interrupts are taken (and a switch may be) between them.
    // The last slice reads the sweep number (T265): any sweep that begins after it no longer has these handles among its roots.
    let mark = loop {
        let done = drain_slice(process);
        // (ORG1: what the slice released is on this thread's dying list: paid here, a slice at a time, with no lock held, and a job exception channel
        // whose user end the slice freed has its kernel end reaped)
        super::wake::pay_dying();
        if let Some(mark) = done {
            super::wake::reap_dead_peers();
            break mark;
        }
        irq::window(); // (T206: interrupts are taken between the slices)
        DRAIN_POINTS.fetch_add(1, Ordering::Relaxed);
    };
    // 2. anything still alive that nothing can reach (reference cycles) is the collector's (KSC6, OD297 layer 4): this teardown asks for a pass, in the
    // section that decides whether one that began after its drain exists, and goes on: it runs no slice of a pass and waits for none. A pass that began after the
    // drain (`mark` was read in the section that finished it, T265) no longer has these handles among its roots and covers it; an older one does not, so the
    // request stays until a pass begins (T265, T278: many processes ending at once share the passes that begin after their drains). What the pass frees is
    // freed after this process is gone, which is garbage's nature: nothing can reach it.
    if !leaves_nothing && super::call::with_section(|s| s.objs().request_pass_after(mark)) {
        super::collector::kick();
    }
}

/// A hart that is going offline (PM1) has flushed its whole TLB and runs no user space: take its bit out of every address space's `ran_on` (KERNEL-V1-SPEC
/// 5.3: it starts with an empty TLB when it comes back, and `ran_on` is written again by each space it installs then). The one clear of a `ran_on` bit,
/// made by the hart whose bit it is, after its flush and before its `online` flag drops. A space that is being torn down is not in the table: its
/// teardown took its set before, and a hart missing from `online` is not asked. Takes no lock (OLF4, C5): the process table is walked under a pin, and the
/// bits are atomics.
pub fn forget_hart(hart: usize) {
    if !USER_READY.load(Ordering::Acquire) {
        return; // (no process has ever been made)
    }
    // (T335 F, KW1: at most `FORGET_SLICE` spaces under one pin, a cursor by process id between them, which survives the table changing and is a preemption
    // point; a process made after the cursor passed has an empty `ran_on`, and nothing runs a user space on this hart now)
    let mut from = Some(0u64);
    while let Some(next) = from {
        from = pinned(|| {
            for (n, (pid, p)) in shared().procs.range_from(next).enumerate() {
                p.aspace.ran_on().forget(hart);
                if n.saturating_add(1) >= FORGET_SLICE {
                    return pid.checked_add(1);
                }
            }
            None
        });
        irq::window();
    }
}

/// The spaces `forget_hart` clears under one pin.
const FORGET_SLICE: usize = 128;

/// What the last teardown's drain left in the epoch bag it drained (`debug_stat` 460: the suite reads it, a teardown leaves none).
pub(super) static LEFT_AT_END: core::sync::atomic::AtomicU64 =
    core::sync::atomic::AtomicU64::new(0);
/// The pages one chunk of a teardown unmaps or gives back (SCHED-SMP-SPEC X4: at most 64; B1: a chunk of 32 is under 100 thousand instructions in the
/// release kernel; sixteen would cost a process's end more than it may).
const TEARDOWN_CHUNK: u64 = 32;
/// The page tables one slice of a teardown frees (the tables of a huge sparse mapping go in slices too: T297, X4; each is 512 entries read).
const TEARDOWN_TABLES: u64 = 16;

/// The harts and ASIDs that ran the removed process's space (a frame of its own: KT13).
#[inline(never)]
fn ran_asids(removed: &ksys::RemovedProc) -> kcore::asid::AsidSnapshot {
    removed.aspace.asids().snapshot_after_change()
}

/// Free the memory of a process that is gone from the table (L19). **No big kernel lock**: the process is private to this thread (nothing can fault in
/// its space, no call can name it), so what is left is the memory locks, taken for one chunk of at most `TEARDOWN_CHUNK` pages at a time and let go
/// between chunks, which are switch points even for a caller whose trap left interrupts off, so that no section is proportional to what the process
/// mapped or owned. Each chunk is shot down in the section that unmapped it, with interrupts off (TLB2, a dying space).
#[inline(never)]
pub(super) fn teardown_memory(pid: u64, removed: ksys::RemovedProc) {
    // (KT9, T177: the address-space cell goes back to the pool when the space is out of it)
    // (the harts that ran the space, taken before the cell is vacated: its threads are all gone, so no hart can install it again, and a hart that ran it
    // and went offline since has flushed; OD158 (1), TLB2: each chunk's shootdown below reaches these)
    // (OD279: the bits stay in the vacated cell, which keeps them until it is armed again, so no set is made here: a teardown allocates nothing it cannot be refused)
    let asids = ran_asids(&removed);
    // (OSP5 item 3, PT2: a walker that found the process's header before `teardown_take` removed it took a share of the cell with no lock; the cell is
    // vacated only after a grace period, when no such walker can still be about to take one, and after every share it took was dropped)
    // (ORG3: the collector's roots walk reads the process's handle table through the same header, under `ProcHead::handles_in`; the table is the record's, dropped
    // at the `drop(process)` below, after this wait, so a walk that found the header before the removal still has its table)
    // (NR5: every call in flight on the space ends, and the threads each held off are woken: they hold shares of the cell, which the wait below is for)
    super::spaceop::abandon_all(&removed.aspace);
    wait_walkers(pid, &removed.aspace);
    // (OLF1: the body comes back by value after a grace period: a call that found the record before it left the table has ended with it, so the record is
    // this thread's alone. The process stays in its box: only the end takes its cell out, KT13)
    let mut process = reclaim(pid, removed);
    teardown_space(&mut process, &asids);
    // (OMM4: a big VMO's pages go back in batches on the memory worker, whose `DRAIN_WORK` each release's section end queued: the teardown does not drain on
    // its own path, so its pages come back when the worker has drained them, as a close's do)
    teardown_vmos(&process);
    if kcore::aspace::DRAIN_PENDING.load(core::sync::atomic::Ordering::Acquire) {
        crate::deferred::queue_drain();
    }
    // 3. what the process was charged
    crate::chaos::point(crate::chaos::Point::Teardown);
    teardown_credits(&process);
    give_back_cell(process);
}

/// The end of `teardown_memory`: the process's cell goes back to the pool. A frame of its own (KT13).
#[inline(never)]
fn give_back_cell(process: kcore::fbox::FBox<Process>) {
    // (the cell is taken by a reference of its own, and the record is dropped in its box: `into_inner` would copy the whole record onto this
    // stack, KT13; once the box is gone the pool's cell has this one holder again)
    let cell = alloc::sync::Arc::clone(&process.aspace);
    drop(process);
    // (OSP3: the cells the process's table published are taken out of the pooled cell and retired through the epoch, so that the next process to use the
    // cell starts with none: a reader that began before this has finished with them before they are freed)
    cell.reset_handle_dir();
    // (KLIM8: the process's record ends before its cell is back in the pool, so the next holder finds the slot free)
    dying::done(cell.index());
    super::shared().as_pool.give(cell);
}

/// The body of the removed record of process `pid`, after a grace period (`ksys::RemovedProc::reclaim`): between looks a switch point, a word on the
/// console after a second, and a panic after `WALKERS_GIVE_UP_NS`, as `wait_walkers`.
#[inline(never)]
#[allow(clippy::panic)] // INVARIANT: as `wait_walkers`: a read section lasts one call's step
fn reclaim(pid: u64, removed: ksys::RemovedProc) -> kcore::fbox::FBox<Process> {
    let mut q = klock::ptab::KernelQuiesce(|_round: u64| irq::window());
    let start = thread::now_ns();
    let mut removed = removed;
    loop {
        match removed.reclaim(&mut q, WALKERS_LOOKS) {
            Ok(body) => return body,
            Err((back, stuck)) => {
                removed = back;
                if thread::now_ns().saturating_sub(start) > WALKERS_GIVE_UP_NS {
                    panic!("the record of process {pid} is still read after a minute: {stuck:?}");
                }
            }
        }
    }
}

/// The looks one call of `klock::ptab::wait_walkers` makes (a share lasts one visit, a few microseconds, held with interrupts off; each look after the
/// first is a switch point).
const WALKERS_LOOKS: u64 = 4096;
/// How long `wait_walkers` waits before it says so on the console, and again each time as long again (a second).
const WALKERS_PATIENCE_NS: u64 = 1_000 * MS;
/// How long it waits before it gives up (a minute: a share held that long is a kernel bug, one that would have made `vacate` panic before).
const WALKERS_GIVE_UP_NS: u64 = 60_000 * MS;

/// Wait until no walker holds a share of process `pid`'s cell (OSP5 item 3, INVARIANTS PT2, `klock::ptab::wait_walkers`): a grace period of the epoch
/// (every section that could have read the removed header has ended), then the cell's count back to the record's own. Holds no lock (the caller let the
/// big lock is gone): a walker it waits for needs only its own space's and family's locks. Between looks a switch point. Allocates nothing. A wait past its
/// patience is said on the console (pid, grace, shares out, looks) and waited again; past `WALKERS_GIVE_UP_NS` it panics with the same.
#[inline(never)]
#[allow(clippy::panic)] // INVARIANT: a walker's share lasts one visit; one held for a minute is a kernel bug, which the panic names (as `vacate`'s did)
fn wait_walkers(pid: u64, cell: &alloc::sync::Arc<klock::aslock::AsCell>) {
    let mut q = klock::ptab::KernelQuiesce(|_round: u64| irq::window());
    // (the shares other than the record's own; no weak reference is ever made to a cell)
    let shares = || alloc::sync::Arc::strong_count(cell).saturating_sub(1);
    let start = thread::now_ns();
    let mut next_word = start.saturating_add(WALKERS_PATIENCE_NS);
    while let Err(stuck) = klock::ptab::wait_walkers(&mut q, shares, WALKERS_LOOKS) {
        let now = thread::now_ns();
        if now < next_word {
            continue;
        }
        next_word = now.saturating_add(WALKERS_PATIENCE_NS);
        let _ = writeln!(
            Console,
            "kernel: teardown of process {pid} waits for walkers: grace over {}, shares {}, {} ms",
            stuck.grace_over,
            stuck.shares,
            now.saturating_sub(start) / MS
        );
        if now.saturating_sub(start) >= WALKERS_GIVE_UP_NS {
            panic!(
                "teardown of process {pid}: a walker's share of its address space was never dropped ({} out)",
                stuck.shares
            );
        }
    }
}

/// `teardown_memory`'s space: taken out of its cell (vacated) and its mappings taken down. A frame of its own (KT13: the space is held here, by value,
/// and is larger since it remembers the frees of its tables, T372).
#[inline(never)]
fn teardown_space(process: &mut ksys::Process, asids: &kcore::asid::AsidSnapshot) {
    let mut aspace = klock::aslock::AsCell::vacate(&mut process.aspace);
    let ran = process.aspace.ran_on().after_change();
    // (by reference below: the space is held by value here alone, one copy of it on the stack and not one a function, KT13)
    teardown_mappings(process.aspace.index(), &mut aspace, &ran, asids);
}

/// `teardown_memory`, part 1.
#[inline(never)]
fn teardown_mappings(
    index: usize,
    aspace: &mut kcore::aspace::AddressSpace,
    ran: &dyn Fn(usize) -> bool,
    asids: &kcore::asid::AsidSnapshot,
) {
    // 1. the mappings, a chunk at a time. Each chunk is unmapped and shot down in one interrupts-off section (X6: the hart cannot change under the
    // shootdown). No hart translates through a dead space (no thread is left to run in it, and its ASIDs are reused only after the cell goes back), so
    // the shootdown is owed before that and before the tables are freed, not before a data frame is (TLB2); the VMOs' references are held until
    // after it (`Gone`);
    // then a preemption point (X4, KW1: a trap from user mode arrives here with interrupts off, so the chunk boundary is where a tick is taken)
    irq::window(); // (what came before in this trap is a stretch of its own: B1)
    let mut gone = kcore::aspace::Gone::new();
    loop {
        let was = irq::save_and_disable();
        let done = teardown_user_chunk(aspace, ran, asids, &mut gone);
        irq::restore(was);
        // (the references of the regions that went, after that section's shootdown (TLB2), one VMO to a section: B1)
        while !gone.is_empty() {
            irq::window();
            let was = irq::save_and_disable();
            teardown_release_one(&mut gone);
            irq::restore(was);
        }
        if done {
            break;
        }
        irq::window();
    }
    irq::window(); // (the last release's section and the first slice of tables are two, not one)
    crate::ledger::dying_tables_freeing(index);
    loop {
        // the tables go in slices, each with a shootdown of its own, inside the locks, so no hart's walk cache outlives them
        let was = irq::save_and_disable();
        let done = teardown_tables_chunk(aspace, ran, asids);
        irq::restore(was);
        if done {
            break;
        }
        irq::window();
    }
    {
        // the root, and what is left, go with a shootdown of their own, inside the locks, so no hart's walk cache outlives them
        let was = irq::save_and_disable();
        teardown_finish(index, &mut *aspace, ran, asids);
        irq::restore(was);
    }
}

/// One chunk of a dying space's mappings (interrupts off): cleared, then flushed by the pages it cleared. The references of the regions that went are
/// left in `gone` for the caller to give back after this (a VMO's last frees its frames, TLB2). A frame of its own (KT13).
#[inline(never)]
fn teardown_user_chunk(
    aspace: &mut kcore::aspace::AddressSpace,
    ran: &dyn Fn(usize) -> bool,
    asids: &kcore::asid::AsidSnapshot,
    gone: &mut kcore::aspace::Gone,
) -> bool {
    let mut mem = crate::vmofam::Session::call();
    let done = aspace.destroy_user_chunk_in(&mut mem, TEARDOWN_CHUNK, gone);
    // (DL10, CONCURRENCY rule 8: the lock of a family with a frozen image, which every program comes to, is not held across the flush. The space is
    // dead, so no hart translates through it: a frame another holder frees meanwhile is reached by nobody)
    if crate::vmofam::frozen_family_open() {
        mem.end();
    }
    // (by the ASIDs the space ran under, on the harts that ran it and on this one)
    crate::smp::flush_gone_space(ran, asids, &aspace.take_batch());
    done
}

/// One of the references a chunk left (interrupts off). A frame of its own (KT13).
#[inline(never)]
fn teardown_release_one(gone: &mut kcore::aspace::Gone) {
    let mut mem = crate::vmofam::Session::call();
    gone.release_one(&mut mem);
}

/// One slice of a dying space's tables (interrupts off): a table's frame is reusable at once, so each ASID is flushed whole. A frame of its own (KT13).
#[inline(never)]
fn teardown_tables_chunk(
    aspace: &mut kcore::aspace::AddressSpace,
    ran: &dyn Fn(usize) -> bool,
    asids: &kcore::asid::AsidSnapshot,
) -> bool {
    let mut f_g = kmem::frame_ops();
    let done = aspace.destroy_tables_chunk(f_g.mm(), TEARDOWN_TABLES);
    crate::smp::flush_gone_space(ran, asids, &aspace.take_batch());
    done
}

/// The root and what is left of a dying space (interrupts off), with the flush of each ASID whole. A frame of its own (KT13).
#[inline(never)]
fn teardown_finish(
    index: usize,
    aspace: &mut kcore::aspace::AddressSpace,
    ran: &dyn Fn(usize) -> bool,
    asids: &kcore::asid::AsidSnapshot,
) {
    let mut f_g = kmem::frame_ops();
    let mut batch = aspace.take_batch();
    batch.note_tables();
    aspace.finish_destroy_user_in_place(f_g.mm());
    crate::ledger::dying_tables_freed(index); // (in this section, interrupts off: the audit stops the other harts where they take interrupts, so it never reads between the frames and this count)
    crate::smp::flush_gone_space(ran, asids, &batch);
}

/// `teardown_memory`, part 2.
#[inline(never)]
fn teardown_vmos(process: &Process) {
    // 2. the VMOs the process owned: the pages of one that nothing else holds go back in chunks, then the VMO itself
    // (popped one at a time, from the process's own lists: nothing is collected, so this cannot fail for want of memory: T248)
    while let Some(id) = next_owned_vmo(process) {
        irq::window(); // a preemption point (X4, KW1)
        let pages = teardown_vmo_pages(id);
        let mut first = 0;
        while first < pages {
            teardown_vmo_chunk(id, first, TEARDOWN_CHUNK.min(pages.saturating_sub(first)));
            first = first.saturating_add(TEARDOWN_CHUNK);
            irq::window();
        }
        teardown_vmo_release(id);
    }
}

/// The next VMO the process owned, taken out of its lists under its `PROC`: its own, then the spawn stacks'.
#[inline(never)]
fn next_owned_vmo(process: &Process) -> Option<kcore::aspace::VmoRef> {
    let mut g = process.lock();
    if let Some(id) = g.vmos.pop() {
        return Some(id);
    }
    let (t, vmo) = g.stacks.first_key_value().map(|(&t, st)| (t, st.vmo))?;
    g.stacks.remove(&t);
    Some(vmo)
}

/// `teardown_vmos`: how many pages VMO `id` has to give back in chunks (0 for one that is shared or not plain). A frame of its own (KT13: a
/// section's session is a large local).
#[inline(never)]
fn teardown_vmo_pages(id: kcore::aspace::VmoRef) -> u64 {
    let mut mem = crate::vmofam::Session::call();
    let f = mem.fam(id);
    if f.vmos.is_unshared_plain(id.id) {
        f.vmos.pages(id.id).unwrap_or(0)
    } else {
        0
    }
}

/// `teardown_vmos`: decommit `n` pages of VMO `id` from `first`, in one section. A frame of its own (KT13).
#[inline(never)]
fn teardown_vmo_chunk(id: kcore::aspace::VmoRef, first: u64, n: u64) {
    let mut mem = crate::vmofam::Session::call();
    let f = mem.fam(id);
    let _ = f.vmos.decommit(f.mm, f.jobs, id.id, first, n);
}

/// `teardown_vmos`: release VMO `id`, in one section. A frame of its own (KT13).
#[inline(never)]
fn teardown_vmo_release(id: kcore::aspace::VmoRef) {
    let mut mem = crate::vmofam::Session::call();
    let f = mem.fam(id);
    let _ = f.vmos.release(f.mm, f.jobs, id.id);
}

/// `teardown_memory`, part 3: the credits of what the process was charged.
#[inline(never)]
fn teardown_credits(process: &Process) {
    // (the process holds its cell: its index is its slot in the dying tables)
    let index = process.aspace.index();
    // (the table's charge is read before the ledger's gate is taken: `HT` comes first)
    let table_charge = process.handles.with_table(|t| t.charged());
    let mut j_g = kmem::jobs();
    let k = j_g.parts();
    // (the root and the tables of its regions, as `teardown_take` counted them)
    let (tables, regions) = crate::ledger::dying_charge(index);
    k.jobs.credit_frames(process.job, tables);
    // (the records of the regions it still had: T297)
    k.jobs.credit(
        process.job,
        Resource::KernelBytes,
        regions.saturating_mul(kcore::job::REGION_RECORD_BYTES),
    );
    k.jobs
        .credit(process.job, Resource::KernelBytes, table_charge);
    k.jobs.credit(
        process.job,
        Resource::KernelBytes,
        kcore::job::PROCESS_RECORD_BYTES,
    );
    // (the process itself is credited in `teardown_end`, with the sync of its job's signals and the release of its use of the job, in one section:
    // a process count of 0 then means every job record a process held is let go too)
    crate::ledger::dying_end(index); // (in this section, inside the ledger's gate: the audit reads with the gate shut)
}

/// Unmap and free the stack `thread_spawn` gave thread `tid` of process `pid`, if it has one, in bounded steps (KLIM4 follow-up): the stack's regions are
/// marked dying, their mappings go a batch at a time (`UNMAP_STEP_PTES` entries), then their page tables a slice at a time (`ksys::TABLE_CHUNK_PAGES` pages,
/// 64 tables), each step a section of its own with the switch point between, and the stack's VMO last. **The total work is the stack's own size**: at most
/// the job's pages and the arena's 32 GiB, `len / TABLE_CHUNK_PAGES` table slices (256 for the whole arena) and as many mapping steps as it has mappings
/// divided by the step. It runs before the thread leaves its process's set (`leave`): while the thread is counted its process cannot be torn down, so no
/// step can find the space gone, and a kill meanwhile changes nothing of it (the whole-process exit leaves the stacks to the teardown, which runs after this thread
/// has left and finds this one already gone from the record). The thread is in the kernel, on its kernel stack, so the stack it stood on in user mode is nobody's; the shootdown
/// of each step comes before its frames can be reused. The stack goes by its range, which holds nothing but the stack's own regions while the arena is the kernel's (OD157 (1)) (T306): a stack its program protected in part (a guard page at its foot,
/// say, which splits the region) is freed whole, not only the region that starts at its base. A frame of its own (KT13: inlined into `leave`, it made `leave`'s frame 176 bytes larger, and
/// the teardown's chain runs under `leave`).
#[inline(never)]
fn free_spawn_stack(pid: u64, tid: Tid) {
    // (the stack stays in the process's record until its last step: a `thread_spawn` that looks for a gap meanwhile still sees its guards, and no stack lands
    // in the part that is dying)
    let Some(Some((st, job))) =
        with_process(pid, |p| p.lock().stacks.get(&tid).map(|st| (*st, p.job)))
    else {
        return;
    };
    let end = st.region.saturating_add(st.len);
    stack_begin(pid, (st.region, end));
    while !stack_unmap_step(pid, (st.region, end)) {
        irq::window(); // (a preemption point: no lock, no epoch section is held between steps)
    }
    let mut at = st.region;
    let mut freed = 0u64;
    while at < end {
        let take = (end.saturating_sub(at) / 4096).min(ksys::TABLE_CHUNK_PAGES);
        freed = freed.saturating_add(stack_tables_step(pid, job, (at, take)));
        at = at.saturating_add(take.saturating_mul(4096));
        irq::window();
    }
    stack_vmo_release(pid, (tid, st.vmo), freed);
}

/// `free_spawn_stack`'s first step: the stack's regions marked dying, so that a fault in them is an exception and no sibling maps over them. A frame of its
/// own (KT13).
#[inline(never)]
fn stack_begin(pid: u64, (start, end): (u64, u64)) {
    let _ = with_process(pid, |p| {
        let mut held = klock::aslock::AsCell::hold(&p.aspace); // (before the memory locks: AS comes first)
        let (_, space) = held.parts();
        let mut mem = crate::vmofam::Session::call();
        // (the stack's own range, whole regions: no split and no record to charge; a range that goes wrong is left to the process's teardown)
        let r = space.unmap_begin_in(&mut mem, start, end.saturating_sub(start));
        debug_assert!(r.is_ok(), "a stack's own range is always whole regions");
    });
}

/// One step of the unmap of the stack's mappings: whether none is left. The harts that ran the space drop their translations before the references the
/// step gives back (a VMO's last frees its frames: TLB2). A frame of its own (KT13).
#[inline(never)]
fn stack_unmap_step(pid: u64, (start, end): (u64, u64)) -> bool {
    with_process(pid, |p| {
        let mut held = klock::aslock::AsCell::hold(&p.aspace);
        let (cell, space) = held.parts();
        let mut mem = crate::vmofam::Session::call();
        let mut gone = kcore::aspace::Gone::new();
        let (done, _) = space.unmap_step_in(
            &mut mem,
            start,
            end,
            ksys::UNMAP_STEP_PTES,
            ksys::UNMAP_STEP_PTES.saturating_mul(kcore::aspace::SCAN_PER_PTE),
            &mut gone,
        );
        crate::smp::flush_space(cell, &space.take_batch(), true);
        gone.release(&mut mem);
        if done {
            space.settle_regions(mem.ledger());
        }
        done
    })
    .unwrap_or(true)
}

/// One slice of the stack's page tables: `pages` pages from `at` freed and credited (the tables no region needs), the translations through them flushed
/// inside the frame operation (OD158 (1), T312, TLB2). Returns how many tables went. A frame of its own (KT13).
#[inline(never)]
fn stack_tables_step(pid: u64, job: kcore::job::JobId, (at, pages): (u64, u64)) -> u64 {
    with_process(pid, |p| {
        let mut held = klock::aslock::AsCell::hold(&p.aspace);
        let (cell, space) = held.parts();
        let mut mem = crate::vmofam::Session::call();
        let (jobs, mm) = mem.jobs_mm();
        space.release_tables_flushed(mm, jobs, job, (at, pages), |a| {
            crate::smp::flush_space(cell, &a.take_batch(), true);
        })
    })
    .unwrap_or(0)
}

/// The end of `free_spawn_stack`: the thread's own reference on the stack's VMO goes, and a flush of what no table slice flushed. A frame of its own (KT13).
#[inline(never)]
fn stack_vmo_release(pid: u64, (tid, vmo): (Tid, kcore::aspace::VmoRef), freed: u64) {
    let _ = with_process(pid, |p| {
        let _ = p.lock().stacks.remove(&tid);
        let mut held = klock::aslock::AsCell::hold(&p.aspace);
        let (cell, space) = held.parts();
        let mut mem = crate::vmofam::Session::call();
        if freed == 0 {
            crate::smp::flush_space(cell, &space.take_batch(), true);
        }
        let f = mem.fam(vmo);
        let _ = f.vmos.release(f.mm, f.jobs, vmo.id);
    });
}

pub(super) fn exit_process(code: i32) -> ! {
    leave(code, true)
}

/// The calling thread ends. With `whole`, its process ends too (`process_exit`, a fault, a
/// kill): every other thread is told to die. Without it (`thread_exit`) only this thread goes,
/// and the process ends when the last thread does. The process is torn down by its last thread
/// (a process started by `process_start`), or by `finish` (one the kernel started).
pub(super) fn leave(code: i32, whole: bool) -> ! {
    // (ORG5: a thread's end and the teardown of its process are not the work of the call the thread was in: the path `thread_end`, kept to the thread's last
    // switch; the thread never returns, so there is no tag to put back)
    #[cfg(not(feature = "fault-census-no-thread-end"))]
    crate::census::enter_off(crate::census::path::THREAD_END);
    if whole {
        LAST_EXIT_CYCLES.store(crate::timer::now(), Ordering::SeqCst);
    }
    // (T335 slice E, OD285: a thread that ends, killed or not, syncs the copies it logged on its way out, so that no other space keeps a translation
    // of what it replaced: nobody else can take its entries. COW1's second clause)
    super::calls::cow_sync();
    // (a thread's own stack goes first, in steps with a switch point between, while the thread is still one of its process's: the record below runs in an epoch
    // read section, where none may come; a whole-process exit leaves the stacks to the teardown)
    if !whole {
        if let Some(pid) = own_pid() {
            free_spawn_stack(pid, thread::current());
        }
    }
    let me = super::call::with_section(|s| leave_record(s, code, whole));
    if let Some(m) = me.as_ref() {
        // (the rest of this thread's CPU timers, past the first batch of `leave_record`, with a preemption point between batches: KW1)
        let tid = thread::current();
        super::call::with_section(|s| {
            cpu_subject_gone(&mut s.objs(), kcore::timer::Subject::Thread(tid))
        });
        // (the siblings first: this leave is now the only one that will wake them; the mark is set before the wakes, which go 16 at a time with a
        // preemption point between batches when no lock is held (KW1), so a sibling that sleeps between two batches sees the mark first. Siblings only
        // when the whole process is going (a futex sleeper is on no queue, and a kill must reach it), and only by the leave that marked it so. A plain
        // `thread_exit` changes nothing a sibling waits on; and once the process is marked (by a kill, which wakes them all after it marked it, or by an
        // earlier whole exit, which does the same) every sibling is woken and sees the mark before it sleeps again. Waking all of them on every exit is
        // quadratic in the thread count: 2047 exits took minutes at four harts (T290))
        if m.first {
            wake_threads_of(m.left.pid);
        }
    }
    // (what the thread's end released is paid **while it is still charged** (HR2, J15): the payment takes a section, has preemption points and may sleep)
    notify();
    // (from here to `thread::exit`, interrupts stay off, on the hart's section, but for a last thread's teardown, which is charged)
    let was = irq::save_and_disable();
    if let Some(mut m) = me {
        let last = super::call::with_section(|s| leave_set(s, &mut m));
        if last {
            irq::restore(was);
            teardown_as(m.left.pid, Some(&m));
        }
    }
    orphan_dying();
    thread::exit()
}

/// What an ending thread is between the two halves of its leave (`leave_record`, `leave_set`).
struct Leaving {
    /// What its record left: its process, its object, its exception room.
    left: ksys::Left,
    detached: bool,
    /// This leave marked the process ending.
    first: bool,
    job: kcore::job::JobId,
    code: i32,
}

/// The first half of [`leave`]: everything of the thread's that may leave something to pay goes, and (with `whole`) its process is marked ending. It stays
/// one of its process's threads, **charged**, until [`leave_set`]. `None` for a thread with no record. **What the thread does to its process comes before
/// it leaves the process's set** (OLF3): while it is counted the process cannot be torn down.
#[inline(never)]
fn leave_record(s: &mut ksys::ProcCx<'_>, code: i32, whole: bool) -> Option<Leaving> {
    let tid = thread::current();
    // (a reader of its own process's record: no step below reaches a switch point)
    let _pin = klock::kdomain::pin();
    let mut left = retire_thread(s, tid)?;
    if let Some(mut p) = left.parked.take() {
        abandon_parked(s, &mut p);
    }
    let pid = left.pid;
    pi_thread_gone(s.shared, tid, pid); // (a PI futex it owned is poisoned, and it leaves the donation graph: L23; nothing allocated, T257)
    let (detached, first, job, code) = account_leave(s, pid, left.obj, code, whole)?;
    Some(Leaving {
        left,
        detached,
        first,
        job,
        code,
    })
}

/// The second half of [`leave`], interrupts off until the thread is gone: it leaves its process's set (from here its process may be torn down by another
/// of its threads), its charge goes back and its object is TERMINATED, so that whoever that wakes finds the room. The last thread of a process it has to
/// tear down itself (true) keeps both until the teardown is over ([`teardown_end`]).
#[inline(never)]
fn leave_set(s: &mut ksys::ProcCx<'_>, m: &mut Leaving) -> bool {
    let tid = thread::current();
    // (held to the end of this function: it keeps the job's record. Once the thread is out of the set a sibling may be the last one and tear the process
    // down, but it waits a grace period before the process gives up its use of the job, and this thread's charge is given back in here)
    let _pin = klock::kdomain::pin();
    // (its exception room goes back to its job: T257; OLF1: the process's last thread moves it to `Ending` in the same hold of `PROC` as the removal)
    // (with the thread's and its process's CPU figures, this thread's last interval counted: in the same hold of `PROC` as the removal, HR2)
    s.finish_leave(
        tid,
        &mut m.left,
        &mut kmem::lazy_jobs(),
        Some(m.code),
        Some(&thread::charge_and_cpu_ns),
    );
    let last = m.left.alive == 0 && m.detached;
    if !last {
        thread_over(s, m);
    }
    last
}

/// A thread's charge goes back to its job, and its object is TERMINATED: in one stretch with interrupts off, after which it runs nothing that needs memory
/// (HR2, INVARIANTS J15). TERMINATED once the thread is out of its process's set: a waiter on it reads a count that no longer has it.
fn thread_over(s: &mut ksys::ProcCx<'_>, m: &Leaving) {
    thread::note_uncharged();
    credit_thread(&mut kmem::lazy_jobs(), m.job);
    if let Some(o) = m.left.obj {
        ipc::thread_mark_terminated(&mut s.objs(), o, m.code);
    }
}

/// What the end of a thread that has given back its charge still left on its dying list (the job object of a job's last process) is the collector's to pay:
/// it takes no section for it (HR2). Interrupts off.
fn orphan_dying() {
    let mut d = thread::dying_get();
    if d.is_quiet() {
        return;
    }
    if let Some(sh) = obj_shared() {
        d.orphan(sh);
        thread::dying_put(kcore::dying::Dying::new());
        super::collector::kick();
    }
}

/// The calls the leaving thread kept parked end with it (CALL3): each record leaves its end, a reply staged in it is freed with its handles closed, and a later
/// reply is CALLER_GONE. The array of four is all it walks. A frame of its own (KT13).
#[inline(never)]
fn abandon_parked(s: &mut ksys::ProcCx<'_>, parked: &mut kcore::parkedset::ParkedSet) {
    for r in parked.drain() {
        let objs = &mut s.objs();
        // (WN6: a call kept after a refused refit has an unread reply, and the section of a thread's end may have no room for a note of its handles)
        ipc::call_end_owed(objs, r.end, r.id, &mut kmem::lazy_jobs());
        objs.release_noted();
    }
}

/// The leaving thread's accounts in its process, while it is still one of the process's threads, and what the rest of its leave needs: whether its
/// process is detached, whether this leave marked it ending, its job, and the code the thread ends with. A frame of its own (KT13).
#[inline(never)]
fn account_leave(
    s: &mut ksys::ProcCx<'_>,
    pid: u64,
    tobj: Option<kcore::object::ObjId>,
    code: i32,
    whole: bool,
) -> Option<(bool, bool, kcore::job::JobId, i32)> {
    let tid = thread::current();
    let shared = s.shared;
    let p = shared.procs.get(&pid)?;
    let first = whole && p.killed().is_none();
    if first {
        // (the mark first: the first code wins, so two exits at once agree on one below)
        mark_whole_exit(p, pid, code);
    }
    // A code the process was already given (by a kill, or by the exit that marked it) wins over this thread's own.
    let code = p.killed().unwrap_or(code);
    let objs = &mut s.objs();
    // (HR2: a timer set on this thread's CPU clock from here on finds its subject gone and fires in the call: the sweep below, and the one that ends it
    // in `leave`, run long before the thread is TERMINATED)
    if let Some(o) = tobj {
        ipc::thread_set_gone(objs, o);
    }
    // (OF2: see `teardown_take`; one batch only: this is inside the epoch pin of `leave_record`, where no switch point may come, and the rest are fired by
    // the thread's exit once the pin is released)
    ipc::cpu_subject_gone_with(objs, kcore::timer::Subject::Thread(tid), &mut |_| false);
    shared.clocks.thread_ended(p.clock);
    if whole {
        // (a whole-process exit leaves the stacks to the teardown)
        set_exit_code(p, code);
    }
    Some((p.detached, first, p.job, code))
}

/// The process's exit code, the first one (`exit_code`, and the cell's word for readers with no lock: ORG4). A frame of its own (KT13).
#[inline(never)]
fn set_exit_code(p: &ksys::Process, code: i32) {
    p.aspace.set_exit_code(code);
}

/// A whole-process exit's mark (`killed`) and the attention it raises: siblings spinning in user mode on other harts must be told (with no periodic tick,
/// L13, nothing else would stop them). KSC2: the process's word moves after the mark, and the harts that run a thread of the process are kicked, no others.
/// A frame of its own (KT13).
#[inline(never)]
fn mark_whole_exit(p: &ksys::Process, pid: u64, code: i32) {
    let cell = &p.aspace;
    crate::smp::raise_attention(
        cell.attention(),
        pid,
        !cfg!(feature = "fault-skip-kill-ipi"),
        || {
            // (the mark is the cell's word, the first code wins: before the bump)
            cell.set_killed(code);
            dying::note(p.aspace.index(), pid, dying::Stage::Ending);
        },
    );
}

/// The leaving thread is marked ended (from here nothing finds it), and with that its flags, its suspend state, its register images and its pending
/// interrupt go: what it had, `None` for a thread with no record. It is still in its process's set.
#[inline(never)]
fn retire_thread(s: &mut ksys::ProcCx<'_>, tid: Tid) -> Option<ksys::Left> {
    crate::fp::thread_gone(tid);
    if let Some(rec) = thread::obs_rec(tid) {
        thread::clear_obs_rec(tid);
        s.objs().obs_retire_rec(rec);
    }
    s.mark_ended(tid)
}

/// Whether the calling thread has a pending `thread_interrupt` (for wait conditions): its own flag, no lock (TTB3).
pub(super) fn interrupted_now() -> bool {
    thread::interrupt_pending_own()
}

/// Take the calling thread's pending interrupt, if any: the blocking call that reports INTERRUPTED does this (`swap(false, Acquire)` on its own flag).
pub(super) fn take_interrupt() -> bool {
    thread::take_interrupt_own()
}

/// `settle_handle_table` for a call that runs with no `OBJ0` (ORG4, A8): the caller's table cell and job from the call's context, the growth settled under its `HT`.
#[inline(never)]
pub(super) fn settle_handle_cell(
    growth: Option<&kcore::handle::Growth>,
    ht: &klock::htcell::HtCell,
    job: JobId,
) {
    if growth.is_some_and(|g| !g.unsettled()) {
        return;
    }
    // (the table's lock before the ledger's gate: the call that ran may hold it still, which `with_table_mut` goes by)
    ht.with_table_mut(|t| {
        let mut j_g = kmem::jobs();
        let j = j_g.parts();
        t.settle_growth(|n| {
            j.jobs
                .charge(job, kcore::job::Resource::KernelBytes, n)
                .is_ok()
        });
    });
}

/// Charge the growth of the calling thread's handle table to its process's job (MM5; `HandleTable::settle_growth`): a job that cannot pay
/// leaves the table unable to grow, so the calls that insert handles say QUOTA (OD188).
pub(super) fn settle_handle_table(growth: Option<&kcore::handle::Growth>) {
    // (the usual syscall grew nothing in its own process's table: two loads and out, before anything is touched. KSC4: the record is that table's, which the call
    // read through the hart when it began, so a table that grew anywhere else, or a thread switched to another hart meanwhile, change nothing)
    if growth.is_some_and(|g| !g.unsettled()) {
        return;
    }
    // (ORG4: the caller's table cell and job from the process's header, with no lock: the same as a converted call's end)
    let Some(pid) = own_pid() else {
        return;
    };
    let Some((ht, job)) = super::call::own_cell(pid) else {
        return;
    };
    // SAFETY: the cell is the caller's process's, found in its header; the caller is a thread of that process, so the process is not torn down while this runs
    // (`CallCx::ht`).
    settle_handle_cell(growth, unsafe { &*ht }, job);
}

/// The exit code the calling thread's process was told to die with (`process_kill`), if any.
///
/// Read with **no lock** (ORG4): the end word of the process's address-space cell, which the kill sets before it raises the attention word.
pub(super) fn killed_now() -> Option<i32> {
    // (a thread that has not been back to user mode has no binding to read: it has no kill to see)
    let pid = own_pid()?;
    let was = irq::save_and_disable();
    let code = {
        let pin = klock::kdomain::pin();
        // SAFETY: the caller is a thread of the process (`own_pid`), so the process is not torn down while this runs (`ProcHead::aspace`'s contract).
        proc_head(pid, &pin).and_then(|h| unsafe { h.aspace() }.killed())
    };
    irq::restore(was);
    code
}

/// Where a stopped process stops, a suspended thread stops (`thread_suspend`, EX1) and a killed one dies: the calling thread's return to user
/// mode. A thread of a process that `process_suspend` stopped, or with either of its suspend counts above 0 (SGN1), sleeps here (woken by id, like a
/// futex sleeper) until `process_resume`, `thread_resume` or a kill; a killed process ends here too. SUSPENDED and STOPPED_AT_USER rise when the thread
/// parks.
/// No lock (OLF2): the marks are atomics of the process's cell and the thread's own flags, the thread's own `THREAD` is taken only when it owes a stop,
/// and nothing is held across the sleep. A pass after a sleep starts again with the publication of the process. Returns with interrupts as they were,
/// and with no switch point since the pass's publication.
pub(super) fn park_while_stopped() {
    loop {
        let (killed, stopped) = publish_and_look();
        let suspended = suspended_now();
        if let Some(code) = killed {
            exit_process(code);
        }
        if !stopped && !suspended {
            return;
        }
        if suspended {
            // (the signal rises, once: the thread has stopped)
            at_return_own();
        }
        set_parked(true);
        thread::wait_unstopping(
            || {
                killed_now().is_some()
                || (!stopped_now() && !suspended_now())
                // (resumed and suspended again before this thread ran: it parks afresh, which raises the signals)
                || park_pending_own()
            },
            || thread::Registered::Yes,
            u64::MAX,
        );
        set_parked(false);
    }
}

/// One pass's publication and look: the hart publishes the calling thread's process and reads its attention word **before** the marks (KSC2, K6: a
/// kill, stop or suspend that lands after this is told to this hart by its kick, or moves the word this hart will find moved at its next trap; a pass
/// after a sleep, perhaps on another hart, publishes there), then the process's kill and stop marks (atomics). No lock.
#[inline(never)]
fn publish_and_look() -> (Option<i32>, bool) {
    let pid = thread::own_part().map(|p| p.pid());
    let looked = pid.and_then(|pid| {
        with_process(pid, |p| {
            super::trap::publish_running(pid, Some((&p.aspace, &*p.handles)));
            (p.killed(), p.stopped())
        })
    });
    looked.unwrap_or_else(|| {
        super::trap::publish_running(0, None);
        (None, false)
    })
}

/// The calling thread, suspended, reached the return to user mode: it parks, and SUSPENDED and STOPPED_AT_USER rise in the thread's own hold if they
/// were not up (`THREAD` before the object's lock, as `suspend_blocks`).
fn at_return_own() {
    let Some(p) = thread::own_part() else {
        return;
    };
    irq::off(|| {
        let mut g = p.lock();
        let obj = g.obj;
        let at = g.suspend_mut().map(|s| (s.return_to_user(), s.words()));
        if let Some((kcore::suspend::AtReturn::Park { raise: true }, words)) = at {
            if let Some(obj) = obj {
                let _ = super::wake::with_irq_view(|v| ipc::hot::thread_set_stop(v, obj, words));
            }
        }
    });
}

/// The calling thread's own part, with its lock held for `f` (a kernel thread has none: `None`).
fn with_own<R>(f: impl FnOnce(&mut ksys::Locked<'_>) -> R) -> Option<R> {
    let p = thread::own_part()?;
    Some(f(&mut p.lock()))
}

/// The calling thread is asleep in the park at the return to user mode, or has left it (its own part, under its own lock: P18).
fn set_parked(on: bool) {
    with_own(|t| t.parked = on);
}

/// Is the calling thread to stop at a wait's head and SUSPENDED not up (a resume and a new suspend came before it ran: `Suspend::head_pending`)? Only
/// the anywhere count asks for that stop (SGN1), and none is owed while it has an exception pending: it is then on its way to the park its fault ends in,
/// and stops nowhere else.
fn head_pending_own() -> bool {
    thread::stop_owed_own()
        && with_own(|t| t.suspend().is_some_and(|s| s.head_pending())).unwrap_or(false)
}

/// Does the calling thread, in the park at the return, owe a signal it has not raised (`Suspend::park_pending`)?
fn park_pending_own() -> bool {
    thread::stop_owed_own()
        && with_own(|t| t.suspend().is_some_and(|s| s.park_pending())).unwrap_or(false)
}

/// A thread that has prepared to block and finds this true was suspended after its look at the flag in `suspend_blocks` and has not recorded its stop: it must not
/// sleep, but cancel its preparation and go round (the head of its wait raises SUSPENDED). The suspender's wake is lost on a thread that has not prepared yet, so this
/// look, made after the preparation, is what closes the window (TTB3: the lock-free suspend has no big lock to make its sample and the target's sleep one step).
/// The `AT_USER` count is not looked at (SGN1): a thread with only that stop pending sleeps on.
///
/// A killed thread owes no stop: `suspend_blocks` records none for it, and a wait that went round for one would never look at its condition, which is
/// where it sees the kill.
pub(crate) fn suspend_unrecorded() -> bool {
    head_pending_own() && killed_now().is_none()
}

/// Is the calling thread to stay out of user mode (`thread_suspend`: a count is above 0; or an exception)? Its own flag first: one load when nothing is,
/// no lock.
pub(super) fn suspended_now() -> bool {
    thread::stop_owed_own()
        && with_own(|t| t.suspend().is_some_and(|s| s.active())).unwrap_or(false)
}

/// Is the calling thread to stop where it is, at a wait's head (`Suspend::may_block`: the anywhere count)?
fn blocked_by_suspend_now() -> bool {
    thread::stop_owed_own()
        && with_own(|t| t.suspend().is_some_and(|s| s.may_block())).unwrap_or(false)
}

/// The entries of `suspend_blocks` that found the thread's `stop_owed` flag set (`debug_stat` 359): the suite's positive control that the raise path ran.
pub(super) static SUSPEND_BLOCKS_FLAGGED: core::sync::atomic::AtomicU64 =
    core::sync::atomic::AtomicU64::new(0);

/// The head of a blocking call's wait loop (`thread::wait_prepared`): a thread that was suspended with no flag (the anywhere count) **stops here** (OLF4: SUSPENDED rises, raised by the
/// thread itself) and sleeps until it is resumed or killed; its call then goes on, so every wait looks at its condition only after. **No object lock**
/// (TTB3, re-review major 1: it is step 1 of every wait): it reads its own `stop_owed` flag; only when that is set it takes its own `THREAD` to record
/// "stopped in its call" and, inside that same hold, raises SUSPENDED in one take of the object's lock through the interrupt view (`THREAD` before `OBJ`:
/// legal), so the word and the state change as one. Nothing is held across the sleep.
pub(crate) fn suspend_blocks() {
    loop {
        let Some(p) = thread::own_part() else {
            return;
        };
        if !p.stop_owed() {
            return;
        }
        if killed_now().is_some() {
            leave_held(p);
            return;
        }
        SUSPEND_BLOCKS_FLAGGED.fetch_add(1, core::sync::atomic::Ordering::Relaxed);
        if !stop_in_call(p) {
            return;
        }
        thread::wait_unstopping(
            || {
                killed_now().is_some()
                    // (the anywhere count is 0: the stop in the call is over, whatever the `AT_USER` count)
                    || !blocked_by_suspend_now()
                    // (resumed and suspended again before this thread ran: it stops afresh, which raises SUSPENDED)
                    || head_pending_own()
            },
            || thread::Registered::Yes,
            u64::MAX,
        );
    }
}

/// A killed thread goes on from its wait to its end and writes its call's reply on the way: one that was held there is stopped no longer, and SUSPENDED
/// falls first, in its own hold, so that no `thread_read_state` reads a frame being written.
#[inline(never)]
fn leave_held(p: &ksys::part::UserPart) {
    irq::off(|| {
        let mut g = p.lock();
        let obj = g.obj;
        if g.suspend_mut().is_some_and(|s| s.abandon_held()) {
            if let Some(obj) = obj {
                let words = g.suspend_mut().map(|s| s.words()).unwrap_or_default();
                let _ = super::wake::with_irq_view(|v| ipc::hot::thread_set_stop(v, obj, words));
            }
        }
    });
}

/// The thread records its stop inside its call and raises SUSPENDED, in one hold of its own `THREAD`. False: it does not stop here (it goes on).
#[inline(never)]
fn stop_in_call(p: &ksys::part::UserPart) -> bool {
    irq::off(|| {
        // (SUSPENDED rises inside the thread's own hold, as `ksys::part_suspend`'s does: the word and the state change as one)
        let mut g = p.lock();
        let obj = g.obj;
        match g.suspend_mut() {
            Some(s) => {
                if s.blocks() {
                    let words = s.words();
                    if let Some(obj) = obj {
                        let _ = super::wake::with_irq_view(|v| {
                            ipc::hot::thread_set_stop(v, obj, words)
                        });
                    }
                }
                s.may_block()
            }
            None => false,
        }
    })
}

/// Is the calling thread's process stopped (`process_suspend`)?
pub(super) fn stopped_now() -> bool {
    thread::own_part().is_some_and(|part| with_process(part.pid(), |p| p.stopped()) == Some(true))
}
