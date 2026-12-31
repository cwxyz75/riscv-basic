//! The process and thread calls that run with **no `OBJ0`** (OLF1): `process_create`, `process_start`, `process_self`, `process_clone_handles` (in steps),
//! `process_suspend`, `process_resume`, `thread_spawn`, and `object_get_info`'s PROCESS and THREAD topics (and the name of a process).
//!
//! Each runs over the shared part of the user state (`super::shared()`, `ksys::Shared`) and the call's own section (`call::CallCx`). What a process
//! record holds is behind the process's `PROC` lock and the words of its cell; the record itself is found with no lock, so every look at one is made in an
//! epoch read section with interrupts off ([`pinned`]), which nothing here leaves over a switch point. A record stays while its `PROC` is held and it is not
//! `Dead` (the teardown takes `PROC` before it takes the record out).

use super::call::CallCx;
use super::jobcalls;
use super::*;
use abi::status::Status;
use abi::Handle;
use kcore::job::JobId;
use kcore::sched::Tid;
use ksys::ProcCx;

/// `f` in an epoch read section with interrupts off (`ksys::ProcTable::get`'s rule for a caller with no `OBJ0`). `f` reaches no switch point.
pub(super) fn pinned<R>(f: impl FnOnce() -> R) -> R {
    let was = irq::save_and_disable();
    let r = {
        let _pin = klock::kdomain::pin();
        f()
    };
    irq::restore(was);
    r
}

/// The calls of this module; `None` for any other (a frame of its own: KT13).
#[inline(never)]
pub(super) fn route(cx: &mut CallCx, n: usize, a: [u64; 6]) -> Option<Reply> {
    Some(match n {
        nr::PROCESS_CREATE => create(cx, a),
        nr::PROCESS_START => start(cx, a),
        nr::PROCESS_SELF | nr::THREAD_SELF => table_call(cx, n, a),
        nr::PROCESS_CLONE_HANDLES => clone_handles(cx, a),
        nr::PROCESS_SUSPEND => stop(cx, a, true),
        nr::PROCESS_RESUME => stop(cx, a, false),
        nr::THREAD_SPAWN => thread_spawn_call(cx, a),
        nr::OBJECT_GET_INFO
            if matches!(a[1], abi::info::PROCESS | abi::info::THREAD)
                || (a[1] == abi::info::NAME && trap::names_a_process(a[0])) =>
        {
            table_call(cx, n, a)
        }
        nr::OBJECT_SET_NAME if trap::names_a_process(a[0]) => table_call(cx, n, a),
        _ => return route_admin(cx, n, a),
    })
}

/// `route`'s calls on exceptions, scheduling limits, jobs and harts (OLF4; a frame of its own: KT13).
#[inline(never)]
fn route_admin(cx: &mut CallCx, n: usize, a: [u64; 6]) -> Option<Reply> {
    Some(match n {
        nr::PROCESS_EXCEPTION_CHANNEL => {
            exception_channel(cx, ksys::exception::Target::Process(a[0]))
        }
        nr::JOB_EXCEPTION_CHANNEL => exception_channel(cx, ksys::exception::Target::Job(a[0])),
        nr::EXCEPTION_RESUME => exception_resume(cx, a),
        nr::THREAD_SET_SCHED => jobcalls::thread_set_sched(cx, a),
        nr::JOB_SET_SCHED => jobcalls::job_set_sched(cx, a),
        nr::JOB_KILL => jobcalls::job_kill(cx, a),
        nr::HART_SET_ONLINE | nr::HART_INFO | nr::SYSTEM_SUSPEND => jobcalls::hart_call(cx, n, a),
        _ => return None,
    })
}

// ---- the exception channels (OLF4) ----

/// `process_exception_channel(process) -> channel` and `job_exception_channel(job) -> channel` (EX2): the user end of the channel the kernel writes the
/// exceptions of that process's threads (or of the processes below that job) on. A job's install covers the subtree **a process at a time**, each its own
/// pinned step with a preemption point after it (KW1); a refused one is undone the same way.
#[inline(never)]
fn exception_channel(cx: &mut CallCx, target: ksys::exception::Target) -> Reply {
    let me = cx.pid;
    let mut install = pinned(|| {
        let shared = shared();
        let mut us = ProcCx {
            shared,
            sec: cx.sec(),
        };
        let _ht = htlocks::TableLocks::one(shared, me); // (the caller's table takes the handle; `HT` before the ledger's gate)
        ksys::exception::install_begin(&mut us, &mut kmem::lazy_jobs(), me, target)
    })
    .map_err(|e| (e, None, None))?;
    let covered = cover(cx, &mut install);
    let made = covered.and_then(|()| {
        pinned(|| {
            let mut us = ProcCx {
                shared: shared(),
                sec: cx.sec(),
            };
            ksys::exception::install_commit(&mut us, &mut kmem::lazy_jobs(), &mut install)
        })
    });
    match made {
        Ok(h) => Ok((Some(h), None)),
        Err(e) => {
            refuse_install(cx, &mut install);
            Err((e, None, None))
        }
    }
}

/// Every process of an install covered, a round at a time with a preemption point after each (a frame of its own: KT13).
#[inline(never)]
fn cover(cx: &mut CallCx, install: &mut ksys::exception::Install) -> Result<(), Status> {
    loop {
        match pinned(|| install_step(cx, install)) {
            // (a caller that was killed stops between two rounds: a target that keeps making threads must not hold its end off)
            Ok(true) if super::lifecycle::killed_now().is_some() => return Err(Status::BadState),
            Ok(true) => cx.window(),
            Ok(false) => return Ok(()),
            Err(e) => return Err(e),
        }
    }
}

/// One round of an install (a frame of its own: KT13).
#[inline(never)]
fn install_step(cx: &mut CallCx, install: &mut ksys::exception::Install) -> Result<bool, Status> {
    let mut us = ProcCx {
        shared: shared(),
        sec: cx.sec(),
    };
    ksys::exception::install_step(&mut us, &mut kmem::lazy_jobs(), install)
}

/// A refused install undone, a process at a time (a frame of its own: KT13).
#[inline(never)]
fn refuse_install(cx: &mut CallCx, install: &mut ksys::exception::Install) {
    pinned(|| {
        let mut us = ProcCx {
            shared: shared(),
            sec: cx.sec(),
        };
        ksys::exception::install_refuse(&mut us, &mut kmem::lazy_jobs(), install);
    });
    while pinned(|| {
        let mut us = ProcCx {
            shared: shared(),
            sec: cx.sec(),
        };
        ksys::exception::uncover_step(&mut us, &mut kmem::lazy_jobs(), install)
    }) {
        // (the step's closes may have woken: `cx.window` makes the wakes first)
        cx.window();
    }
}

/// `exception_resume(exception, how)` (EX2): RETRY, NEXT or KILL.
#[inline(never)]
fn exception_resume(cx: &mut CallCx, a: [u64; 6]) -> Reply {
    let me = cx.pid;
    let r = pinned(|| {
        let mut us = ProcCx {
            shared: shared(),
            sec: cx.sec(),
        };
        ksys::exception::exception_resume(&mut us, &mut kmem::lazy_jobs(), me, a[0], a[1])
    })
    .map_err(|e| (e, None, None))?;
    cx.wake_before_waiting();
    calls::act_on_resolution(Some(r));
    Ok((None, None))
}

// ---- process_create ----

/// `process_create(job, flags)`. A `job_kill` that ran while the process was being made (its walk may have looked at the job before the process was in
/// it) is applied to the new process here: it is created, and killed with that kill's code.
#[inline(never)]
fn create(cx: &mut CallCx, a: [u64; 6]) -> Reply {
    let me = cx.pid;
    // (before the charge: a kill that marked after this look, and before the charge, has already made the charge fail)
    let kills = kmem::job_heads().kills();
    let made = pinned(|| create_pinned(cx, me, a, kills));
    let (handle, killed) = made.map_err(|e| (e, None, None))?;
    if let Some((pid, code)) = killed {
        request_kill(pid, code);
    }
    Ok((Some(handle), None))
}

/// What `create_pinned` made: the caller's handle, and the new process and its code when a `job_kill` overlapped.
type Created = (u64, Option<(u64, i32)>);

/// The three steps under the creator's table lock: the charge, the build under the memory locks, the publish holding none (OSP4 part 2).
#[inline(never)]
fn create_pinned(cx: &mut CallCx, me: u64, a: [u64; 6], kills: u64) -> Result<Created, Status> {
    let shared = shared();
    let mut us = ProcCx {
        shared,
        sec: cx.sec(),
    };
    let _ht = htlocks::TableLocks::one(shared, me); // (the creator's table takes the process's first handle; `HT` before `AS` and the memory locks)
    let kernel_half_ok = kmem::kernel_half_unchanged(); // (before the memory locks: it takes them itself)
    let payer =
        ksys::process_create_charge(&mut us, &mut kmem::lazy_jobs(), kernel_half_ok, me, a)?;
    let built = match build(&mut us, payer) {
        Ok(b) => b,
        Err(e) => {
            // (JBO1: the process's count in its job, after the memory locks)
            ksys::process_create_unbuilt(&mut us, kmem::job_heads(), payer);
            return Err(e);
        }
    };
    let handle = publish(&mut us, me, built)?;
    Ok((handle, overlapped_kill(shared, me, handle, kills)))
}

/// The new process behind `handle` and the code of a `job_kill` of its job or an ancestor made since `kills`, if there was one.
#[inline(never)]
fn overlapped_kill(shared: &ksys::Shared, me: u64, handle: u64, kills: u64) -> Option<(u64, i32)> {
    if kmem::job_heads().kills() == kills {
        return None;
    }
    let caller = shared.procs.get(&me)?;
    let (_, pid, ..) = ipc::process_of(
        &shared.reg,
        &caller.handles,
        Handle(handle),
        abi::rights::Rights::NONE,
    )
    .ok()?;
    let job = shared.procs.get(&pid)?.job;
    let code = kmem::job_heads().killed_since(job, kills)?;
    Some((pid, code))
}

/// `process_create`'s build under the memory locks (held in this frame alone: KT13), taking no object.
#[inline(never)]
fn build(us: &mut ProcCx<'_>, payer: kcore::job::Payer) -> Result<ksys::CreateBuilt, Status> {
    let mut mem = crate::vmofam::Session::call();
    let (jobs, mm) = mem.jobs_mm();
    ksys::process_create_build(
        us,
        mm,
        jobs,
        &kmem::kernel_table(),
        payer,
        calls::random_stack_hint(),
    )
}

/// `process_create`'s publish: the objects taken holding no memory lock; a refusal drops the page table in a section of its own, after them.
#[inline(never)]
fn publish(us: &mut ProcCx<'_>, me: u64, built: ksys::CreateBuilt) -> Result<u64, Status> {
    ksys::process_create_publish(
        us,
        &mut kmem::lazy_jobs(),
        &mut |t| {
            let mut mem = crate::vmofam::Session::call();
            kcore::pagetable::PageTable::destroy_user(t, kcore::vmofam::MemAccess::mm(&mut mem));
        },
        me,
        built,
    )
}

// ---- process_start ----

/// Why a start did not happen, and the process the caller owes the teardown of (a kill landed while it was `Starting`).
struct Refused {
    status: Status,
    teardown: Option<u64>,
}

impl From<Status> for Refused {
    fn from(status: Status) -> Refused {
        Refused {
            status,
            teardown: None,
        }
    }
}

/// `process_start(process, entry, sp, bootstrap, arg, features)`.
#[inline(never)]
fn start(cx: &mut CallCx, a: [u64; 6]) -> Reply {
    let pin = thread::take_spawn_pin(); // (T226: the test-only pin is consumed by this call, whatever its outcome)
    if !thread::user_thread_ids_left() {
        return bad(Status::NoMemory);
    }
    // (the kernel stack first: NO_MEMORY with nothing changed, before any other error; a refusal frees it)
    let Some(prepared) = thread::prepare_user_thread() else {
        return bad(Status::NoMemory);
    };
    let me = cx.pid;
    match pinned(|| start_pinned(cx, me, a, prepared, pin)) {
        Ok(()) => Ok((None, None)),
        Err(r) => {
            if let Some(pid) = r.teardown {
                wake::teardown_unstarted(pid);
            }
            bad(r.status)
        }
    }
}

/// The tables, the record copied in under the caller's `AS`, the start under the target's, then the commit and the spawn under the target's `PROC`.
#[inline(never)]
fn start_pinned(
    cx: &mut CallCx,
    me: u64,
    a: [u64; 6],
    prepared: thread::PreparedThread,
    pin: Option<usize>,
) -> Result<(), Refused> {
    let shared = shared();
    // (the caller's and the target's tables: the bootstrap handle moves between them; the kernel's, for the first thread's exception room)
    let target = ksys::start_target(&shared.reg, &shared.procs, me, a[0]).unwrap_or(me);
    let _ht = htlocks::TableLocks::of_call(shared, me, nr::PROCESS_START, &a);
    let mut kt = htlocks::KernelHold::if_covered(shared, target);
    let mut us = ProcCx {
        shared,
        sec: cx.sec(),
    };
    let rec = start_record(shared, me, a)?;
    // (the room for the first thread in the target's sets is made under its `PROC`, which comes before the `AS` the start holds)
    if let Some(p) = shared.procs.get(&rec.target()) {
        ksys::process_start_reserve(p)?;
    }
    start_and_spawn(&mut us, me, &rec, &mut kt, prepared, pin)
}

/// The start under the target's `AS`, then the commit and the spawn under its `PROC` (the call's `Spawn` lives in this frame only: KT13).
#[inline(never)]
fn start_and_spawn(
    us: &mut ProcCx<'_>,
    me: u64,
    rec: &ksys::StartRecord,
    kt: &mut htlocks::KernelHold,
    prepared: thread::PreparedThread,
    pin: Option<usize>,
) -> Result<(), Refused> {
    let shared = us.shared;
    let tpid = rec.target();
    let mut spawn = match start_in(us, me, rec) {
        Ok(s) => s,
        Err(e) => return Err(refused(shared, tpid, e)),
    };
    #[allow(clippy::expect_used)] // INVARIANT: a `Starting` process is torn down by its start alone
    let p = shared.procs.get(&tpid).expect("a starting process stays");
    let mut g = match commit_with_room(us, (me, rec), p, kt, &mut spawn) {
        Ok(g) => g,
        Err(e) => return Err(refused(shared, tpid, e)),
    };
    spawn_registered(us, prepared, &mut spawn, pin, (p, &mut g));
    Ok(())
}

/// The start committed under the process's `PROC`, which is returned held, taken when the first thread's exception room covers it (OLF4, P25: a
/// channel installed since the room was made: let go, make it again, look again). The kernel's table is `HT`, taken before the process's lock, never
/// under it. On a refusal of the room the start is abandoned.
#[inline(never)]
fn commit_with_room<'p>(
    us: &mut ProcCx<'_>,
    call: (u64, &ksys::StartRecord),
    p: &'p ksys::Process,
    kt: &mut htlocks::KernelHold,
    spawn: &mut ksys::Spawn,
) -> Result<ksys::ProcGuard<'p>, Status> {
    let shared = us.shared;
    let mut g = p.lock();
    while ksys::process_start_room_off(shared, spawn) {
        drop(g);
        remake_room(us, kt, spawn)?;
        g = p.lock();
    }
    ksys::process_start_commit(us, &mut kmem::lazy_jobs(), call, p, spawn)?;
    Ok(g)
}

/// The first thread's room made to fit (no `PROC` held); on a refusal the start is abandoned.
#[inline(never)]
fn remake_room(
    us: &mut ProcCx<'_>,
    kt: &mut htlocks::KernelHold,
    spawn: &mut ksys::Spawn,
) -> Result<(), Status> {
    let shared = us.shared;
    if !shared.ktable.held() {
        *kt = htlocks::KernelHold::if_covered(shared, spawn.pid);
    }
    ksys::process_start_room_fit(us, &mut kmem::lazy_jobs(), spawn)
        .inspect_err(|_| abandon_start(us, spawn))
}

/// A start given up after its first section: the library comes out of the target again (under its space, while it is still `Starting`), then the rest
/// goes back. A frame of its own (KT13).
#[inline(never)]
fn abandon_start(us: &mut ProcCx<'_>, spawn: &mut ksys::Spawn) {
    {
        let mut held = AsLocks::one(us.shared, spawn.pid);
        let mut mem = crate::vmofam::Session::call();
        ksys::process_start_unmap(
            us.shared,
            &mut held,
            &mut mem,
            &mut syslib::KernelLib,
            spawn,
        );
    }
    ksys::process_start_abandoned(us, &mut kmem::lazy_jobs(), spawn);
}

/// A start refused with `status`, with the teardown it owes.
fn refused(shared: &ksys::Shared, pid: u64, status: Status) -> Refused {
    Refused {
        status,
        teardown: owed(shared, pid),
    }
}

/// The process whose teardown a failed start owes: `pid`, if a kill landed while it was `Starting`.
fn owed(shared: &ksys::Shared, pid: u64) -> Option<u64> {
    shared
        .procs
        .get(&pid)
        .filter(|p| p.aspace.life().take_owed())
        .map(|_| pid)
}

/// `ksys::process_start_record` under the caller's address-space lock and the memory locks (both let go on return: a frame of its own, KT13).
#[inline(never)]
fn start_record(shared: &ksys::Shared, me: u64, a: [u64; 6]) -> Result<ksys::StartRecord, Status> {
    let mut own = AsLocks::one(shared, me);
    let mut mem = crate::vmofam::Session::call();
    ksys::process_start_record(shared, &mut own, &mut mem, me, a)
}

/// `ksys::process_start` under the target's address-space lock, with the system library mapped from this machine's memory (both held only in this frame).
#[inline(never)]
fn start_in(us: &mut ProcCx<'_>, me: u64, rec: &ksys::StartRecord) -> Result<ksys::Spawn, Status> {
    let mut held = AsLocks::one(us.shared, rec.target());
    let mut mem = crate::vmofam::Session::call();
    syslib::ensure(&mut mem);
    // (a library built just now leaves its family's section open: it ends before the start takes objects and the target's space, which come before
    // the memory locks, OSP4 part 2)
    kcore::vmofam::MemAccess::end(&mut mem);
    ksys::process_start(us, &mut held, &mut mem, &mut syslib::KernelLib, me, rec)
}

/// Spawn the kernel thread a call made a start for, on the stack prepared for it, and register it (EX1), under its process's `PROC`, which the caller holds:
/// the new thread's first act waits for that lock, so it does nothing before it is in its process's set and has its room. Its start is in its record
/// before the record is in the table (P6). Cannot fail.
#[inline(never)]
fn spawn_registered(
    us: &mut ProcCx<'_>,
    prepared: thread::PreparedThread,
    spawn: &mut ksys::Spawn,
    pin: Option<usize>,
    (p, g): (&ksys::Process, &mut ksys::ProcInner),
) -> Tid {
    let clock = p.clock;
    // (TTB3: the user part goes into the record at the insert, complete)
    let part = spawn.take_part();
    // (the negative control of `a_thread_runs_only_after_its_record_is_complete`: the start of a thread that carries the test's mark in `tp` is written
    // after the thread is runnable)
    #[cfg(feature = "fault-start-after-wake")]
    let late = part.as_ref().and_then(|p| {
        p.try_lock().and_then(|mut t| {
            if t.start.is_some_and(|s| s.tp >> 48 == 0x5742) {
                t.start.take()
            } else {
                None
            }
        })
    });
    let tid = thread::spawn_prepared(
        prepared,
        "user",
        spawn.prio,
        user_thread_main,
        0,
        pin,
        (clock, part),
    );
    #[cfg(feature = "fault-start-after-wake")]
    if late.is_some() {
        let began = crate::timer::now_ns();
        while crate::timer::now_ns().saturating_sub(began) < 200_000 {
            core::hint::spin_loop();
        }
        if late.is_some() {
            us.shared.with_thread(tid, |t| t.start = late);
        }
    }
    us.shared.clocks.thread_started(clock); // (OF2: how many threads can run the process's clock at once, for its alarm's arming)
    ksys::thread_registered_locked(us, tid, spawn, Some((p, g)));
    tid
}

// ---- thread_spawn ----

/// `thread_spawn(process, args) -> handle, tid` (SYSCALLS.md, SCHED-SMP-SPEC 5.3).
#[inline(never)]
fn thread_spawn_call(cx: &mut CallCx, a: [u64; 6]) -> Reply {
    let pin = thread::take_spawn_pin(); // (T226: the test-only pin is consumed by this call, whatever its outcome)
    if !thread::user_thread_ids_left() {
        return bad(Status::NoMemory);
    }
    // (the kernel stack first: NO_MEMORY with nothing changed, before any other error)
    let Some(prepared) = thread::prepare_user_thread() else {
        return bad(Status::NoMemory);
    };
    let me = cx.pid;
    // (a stack of more than `ksys::TABLE_CHUNK_PAGES` pages has its page tables built a slice at a time first, each a section of its own with the switch point
    // between, and never inside the epoch read section the spawn runs in: KLIM4 follow-up)
    let plan = spawn_plan(cx, me, a);
    spawn_rounds(cx, (me, a), (Some(prepared), pin), plan)
}

/// `thread_spawn_call` after the first plan: the rounds of `ksys::spawn_rounds` (T372, CONCURRENCY rule 1: a spawn that finds the tables stale says so to
/// this loop (`SpawnErr::Stale`), never to the caller). A frame of its own (KT13).
#[inline(never)]
fn spawn_rounds(
    cx: &mut CallCx,
    (me, a): (u64, [u64; 6]),
    (prepared, pin): (Option<thread::PreparedThread>, Option<usize>),
    plan: Option<ksys::TablePlan>,
) -> Reply {
    let mut ops = KSpawn {
        cx,
        me,
        a,
        prepared,
        pin,
    };
    ksys::spawn_rounds(plan, &mut ops)
}

/// The kernel's sections of a `thread_spawn` (`ksys::SpawnOps`).
struct KSpawn<'a> {
    cx: &'a mut CallCx,
    me: u64,
    a: [u64; 6],
    prepared: Option<thread::PreparedThread>,
    pin: Option<usize>,
}

impl ksys::SpawnOps<Reply> for KSpawn<'_> {
    fn once(&mut self, plan: &mut ksys::TablePlan) -> Result<Reply, ksys::Stale> {
        let (me, a, pin) = (self.me, self.a, self.pin);
        spawn_once(self.cx, (me, a), (&mut self.prepared, pin), plan)
    }
    fn plain(&mut self) -> Result<Reply, ksys::Stale> {
        // (HR1, a test: a round that closes a handle and is stale, `debug_stat` 453)
        #[cfg(feature = "fault-alloc")]
        match crate::heap::faultalloc::take_spawn_stale() {
            0 => {}
            h => {
                if let Some(p) = super::shared().procs.get(&self.me) {
                    let _ = p.handles.lock().close(&mut self.cx.objs(), Handle(h));
                }
                return Err(ksys::Stale);
            }
        }
        let (me, a, pin) = (self.me, self.a, self.pin);
        spawn_plain(self.cx, (me, a), (&mut self.prepared, pin))
    }
    fn fresh(&mut self) -> Option<ksys::TablePlan> {
        spawn_plan(self.cx, self.me, self.a)
    }
    fn undo(&mut self, plan: &mut ksys::TablePlan) {
        super::calls::map_undo(self.cx, plan);
    }
    fn window(&mut self) {
        // (the switch point between two rounds: nothing is held, no pin or epoch section is open; the spawn's undo may have woken, `cx.window`)
        self.cx.window();
    }
}

/// `thread_spawn_call` for a call with no large stack (or one that will be refused): the spawn itself. `Err`: a stack that turned large since the plan was made
/// is stale, and the caller plans it. A frame of its own (KT13).
#[inline(never)]
fn spawn_plain(
    cx: &mut CallCx,
    (me, a): (u64, [u64; 6]),
    (prepared, pin): (&mut Option<thread::PreparedThread>, Option<usize>),
) -> Result<Reply, ksys::Stale> {
    let Some(prepared) = prepared.take().or_else(thread::prepare_user_thread) else {
        return Ok(bad(Status::NoMemory));
    };
    match pinned(|| spawn_pinned(cx, me, a, (prepared, pin), ksys::SPAWN_SLICED)) {
        Ok((handle, tid)) => Ok(Ok((Some(handle), Some(tid)))),
        // (the tables are stale: the rounds build what is missing and ask again; any other refusal is the call's answer, and a need it posted (a page of the
        // record that is absent, NR1) is the kernel's remake, which `bad` carries to the trap loop)
        Err(ksys::SpawnErr::Stale) => Err(ksys::Stale),
        Err(ksys::SpawnErr::Status(e)) => Ok(bad(e)),
    }
}

/// One round of a spawn with a large stack: the slices, then the spawn. `Err`: the tables went stale (what was built stays: the next round builds what is
/// missing, or the caller gives it back when the record asks for another stack). A frame of its own (KT13).
#[inline(never)]
fn spawn_once(
    cx: &mut CallCx,
    (me, a): (u64, [u64; 6]),
    (prepared, pin): (&mut Option<thread::PreparedThread>, Option<usize>),
    plan: &mut ksys::TablePlan,
) -> Result<Reply, ksys::Stale> {
    if let Err(e) = super::calls::map_build(cx, plan) {
        super::calls::map_undo(cx, plan);
        return Ok(bad(e));
    }
    let Some(prepared) = prepared.take().or_else(thread::prepare_user_thread) else {
        super::calls::map_undo(cx, plan);
        return Ok(bad(Status::NoMemory));
    };
    let pre = ksys::spawn_pre(plan.start, plan.pages, plan.gen);
    match pinned(|| spawn_pinned(cx, me, a, (prepared, pin), pre)) {
        Ok((handle, tid)) => Ok(Ok((Some(handle), Some(tid)))),
        Err(ksys::SpawnErr::Stale) => Err(ksys::Stale),
        Err(ksys::SpawnErr::Status(e)) => {
            super::calls::map_undo(cx, plan);
            Ok(bad(e))
        }
    }
}

/// The plan for a large stack's tables (`ksys::thread_spawn_plan`), with the locks the checks need, in a section of its own: `None` when the call has no
/// such stack or will be refused (the call itself says why). Changes nothing. A frame of its own (KT13).
#[inline(never)]
fn spawn_plan(cx: &mut CallCx, me: u64, a: [u64; 6]) -> Option<ksys::TablePlan> {
    pinned(|| spawn_plan_pinned(cx, me, a))
}

/// `spawn_plan`'s section: the record, the target's `PROC` and `AS`, the memory locks (all let go on return). A frame of its own (KT13).
#[inline(never)]
fn spawn_plan_pinned(cx: &mut CallCx, me: u64, a: [u64; 6]) -> Option<ksys::TablePlan> {
    let shared = shared();
    let creator = calls::creator_prio(shared);
    let tpid = ksys::spawn_target(&shared.reg, &shared.procs, me, a[0])?;
    let p = shared.procs.get(&tpid)?;
    let mut us = ProcCx {
        shared,
        sec: cx.sec(),
    };
    let rec = spawn_plan_record(shared, me, a)?;
    let mut g = p.lock();
    plan_in(&mut us, (me, creator, &a), &rec, (tpid, p, &mut g))
}

/// The record for the plan (a frame of its own: KT13). The plan only looks: a page the record is in that is absent is waited for by the call itself, which
/// copies it again, so the need the copy posted is dropped here (NR1).
#[inline(never)]
fn spawn_plan_record(shared: &ksys::Shared, me: u64, a: [u64; 6]) -> Option<ksys::SpawnRecord> {
    let rec = spawn_record(shared, me, a).ok();
    let _ = crate::vmofam::take_need();
    rec
}

/// `ksys::thread_spawn_plan` under the target's address-space lock and the memory locks (a frame of its own, KT13).
#[inline(never)]
fn plan_in(
    us: &mut ProcCx<'_>,
    (me, creator, a): (u64, kcore::sched::Prio, &[u64; 6]),
    rec: &ksys::SpawnRecord,
    (tpid, p, g): (u64, &ksys::Process, &mut ksys::ProcInner),
) -> Option<ksys::TablePlan> {
    let mut held = AsLocks::one(us.shared, tpid);
    let mut mem = crate::vmofam::Session::call();
    ksys::thread_spawn_plan(
        us,
        &mut held,
        &mut mem,
        (me, creator),
        (a, rec),
        Some((p, g)),
    )
}

/// The caller's table (and the kernel's when the target is covered), the record copied in under the caller's `AS`, then the target's `PROC` over the call,
/// the spawn and the registration (`PROC` before `AS`; nothing takes `HT` under `PROC`).
#[inline(never)]
fn spawn_pinned(
    cx: &mut CallCx,
    me: u64,
    a: [u64; 6],
    (prepared, pin): (thread::PreparedThread, Option<usize>),
    pre: u128,
) -> Result<(u64, Tid), ksys::SpawnErr> {
    let shared = shared();
    let creator = calls::creator_prio(shared);
    let _ht = htlocks::TableLocks::one(shared, me); // (the thread's handle goes into the caller's table)
    let target = ksys::spawn_target(&shared.reg, &shared.procs, me, a[0]);
    let kt = htlocks::KernelHold::if_covered(shared, target.unwrap_or(me));
    let mut us = ProcCx {
        shared,
        sec: cx.sec(),
    };
    spawn_read(
        &mut us,
        (me, creator, &a, &pre),
        (target, kt),
        (prepared, pin),
    )
}

/// `spawn_pinned` once the table locks are taken: the record read, then the call (a frame of its own: KT13).
#[inline(never)]
fn spawn_read(
    us: &mut ProcCx<'_>,
    (me, creator, a, pre): (u64, kcore::sched::Prio, &[u64; 6], &u128),
    (target, kt): (Option<u64>, htlocks::KernelHold),
    (prepared, pin): (thread::PreparedThread, Option<usize>),
) -> Result<(u64, Tid), ksys::SpawnErr> {
    let shared = us.shared;
    let rec = spawn_record(shared, me, *a)?;
    match target.and_then(|t| shared.procs.get(&t).map(|p| (t, p))) {
        Some(found) => spawn_locked(
            us,
            (me, creator, a, pre),
            &rec,
            (found, kt),
            (prepared, pin),
        ),
        // (the call refuses the handle with the same lookup, before it reaches a space or a process)
        None => Err(spawn_refused(us, (me, creator, a), &rec).into()),
    }
}

/// The refusal of a `thread_spawn` whose handle names no process: the call's own checks say which (a frame of its own: KT13).
#[inline(never)]
fn spawn_refused(
    us: &mut ProcCx<'_>,
    (me, creator, a): (u64, kcore::sched::Prio, &[u64; 6]),
    rec: &ksys::SpawnRecord,
) -> Status {
    let mut held = AsLocks::none();
    let mut mem = crate::vmofam::Session::call();
    ksys::thread_spawn_locked(us, &mut held, &mut mem, (me, creator), (a, 0), rec, None)
        .err()
        .map_or(Status::BadState, ksys::SpawnErr::status)
}

/// `spawn_pinned` once the target is found (a frame of its own: KT13).
#[inline(never)]
fn spawn_locked(
    us: &mut ProcCx<'_>,
    (me, creator, a, pre): (u64, kcore::sched::Prio, &[u64; 6], &u128),
    rec: &ksys::SpawnRecord,
    ((tpid, p), mut kt): ((u64, &ksys::Process), htlocks::KernelHold),
    (prepared, pin): (thread::PreparedThread, Option<usize>),
) -> Result<(u64, Tid), ksys::SpawnErr> {
    let mut g = p.lock();
    // (a channel began to cover the target since the look: the kernel's table is taken before the process's lock, never under it)
    if ksys::exception::covered(us.shared, tpid) && !us.shared.ktable.held() {
        drop(g);
        kt = htlocks::KernelHold::if_covered(us.shared, tpid);
        g = p.lock();
    }
    let _kt = kt;
    spawn_held(
        us,
        (me, creator, a, pre),
        rec,
        (tpid, p, &mut g),
        (prepared, pin),
    )
}

/// `spawn_locked` with the target's `PROC` held: the call, then the spawn and its registration (the `Spawn` lives in this frame only: KT13).
#[inline(never)]
fn spawn_held(
    us: &mut ProcCx<'_>,
    (me, creator, a, pre): (u64, kcore::sched::Prio, &[u64; 6], &u128),
    rec: &ksys::SpawnRecord,
    (tpid, p, g): (u64, &ksys::Process, &mut ksys::ProcInner),
    (prepared, pin): (thread::PreparedThread, Option<usize>),
) -> Result<(u64, Tid), ksys::SpawnErr> {
    let mut spawn = spawn_in(us, (me, creator, a, pre), rec, (tpid, p, g))?;
    Ok((
        spawn.handle,
        spawn_registered(us, prepared, &mut spawn, pin, (p, g)),
    ))
}

/// `ksys::thread_spawn_locked` under the target's address-space lock and the memory locks (both let go on return, before the registration takes the
/// thread table: TTB3; a frame of its own, KT13).
#[inline(never)]
fn spawn_in(
    us: &mut ProcCx<'_>,
    (me, creator, a, pre): (u64, kcore::sched::Prio, &[u64; 6], &u128),
    rec: &ksys::SpawnRecord,
    (tpid, p, g): (u64, &ksys::Process, &mut ksys::ProcInner),
) -> Result<ksys::Spawn, ksys::SpawnErr> {
    let mut held = AsLocks::one(us.shared, tpid);
    let mut mem = crate::vmofam::Session::call();
    ksys::thread_spawn_locked(
        us,
        &mut held,
        &mut mem,
        (me, creator),
        (a, *pre),
        rec,
        Some((p, g)),
    )
}

/// `ksys::thread_spawn_record` under the caller's address-space lock and the memory locks (both let go on return: a frame of its own, KT13).
#[inline(never)]
fn spawn_record(shared: &ksys::Shared, me: u64, a: [u64; 6]) -> Result<ksys::SpawnRecord, Status> {
    let mut own = AsLocks::one(shared, me);
    let mut mem = crate::vmofam::Session::call();
    ksys::thread_spawn_record(shared, &mut own, &mut mem, me, a)
}

// ---- suspend and resume ----

/// `process_suspend(process)` and `process_resume(process)` (SIG2): stop or continue every thread of a process. Both need SUSPEND on the handle, are
/// idempotent, and refuse an ended process (BAD_STATE). A process may stop itself: its calling thread parks as it returns.
#[inline(never)]
fn stop(cx: &mut CallCx, a: [u64; 6], stop: bool) -> Reply {
    let ph = Handle(a[0]);
    let me = cx.pid;
    let tpid = pinned(|| -> Result<u64, Status> {
        let shared = shared();
        let tpid = ksys::stop_target(&mut cx.objs(), &shared.procs, me, ph, stop)?;
        // (KSC2: the process's word moves after the mark, which `stop_target` made; a stop kicks the harts that run a thread of it, a resume none)
        if let Some(p) = shared.procs.get(&tpid) {
            if stop {
                crate::smp::raise_attention(p.aspace.attention(), tpid, true, || ());
            } else {
                p.aspace.attention().bump();
            }
        }
        Ok(tpid)
    })
    .map_err(|e| (e, None, None))?;
    if !stop {
        // (the wakes of RESUMED's waiters first: on the thread's own section they are on the answer's chain, and waking the threads takes preemption
        // points)
        cx.wake_before_waiting();
        wake_threads_of(tpid);
    }
    Ok((None, None))
}

// ---- process_clone_handles, in steps (OD407 (5), KLIM5) ----

/// `process_clone_handles(source, target)`: the checks and the mark on the target's table in one section, then the room for the copy and the copy itself, a
/// step a section ([`ksys::clone_handles_step`]: [`kcore::handle::CLONE_RESERVE`] slots of room or [`kcore::handle::CLONE_SLICE`] of copy), each holding the
/// target's table (the room) or the two tables (ascending, as one section has always held them: P31; the copy) and ended before the preemption point after it. **What bounds the total work** is the
/// source's slot count, at most `kcore::handle::MAX_SLOTS` (the 24 bits of a handle value): every step does a bounded amount of work, and there are at
/// most that many slots over a step's size of them. **No window is taken in an epoch pin**: a section is a `pinned` closure, and the window comes after it.
/// A caller that is killed between two steps ends the call (BAD_STATE, a reply nobody reads): the target is given back as it was while the room is made, and
/// stays marked, which nothing can start, once the copy has begun; it is torn down with its creator's handle or its job, giving back what the copy took.
#[inline(never)]
fn clone_handles(cx: &mut CallCx, a: [u64; 6]) -> Reply {
    let me = cx.pid;
    let mut run = match pinned(|| clone_begin_section(cx, me, &a)).map_err(|e| (e, None, None))? {
        Some(run) => run,
        None => return Ok((None, None)),
    };
    loop {
        match pinned(|| clone_step_section(cx, me, &a, &mut run)) {
            Ok(true) => return Ok((None, None)),
            // (a caller that was killed stops between two steps, as an install does)
            Ok(false) if super::lifecycle::killed_now().is_some() => {
                pinned(|| clone_cancel_section(cx, me, &a, &run));
                return Err((Status::BadState, None, None));
            }
            Ok(false) => cx.window(),
            Err(e) => return Err((e, None, None)),
        }
    }
}

/// The first section of `process_clone_handles`: the tables the handles name, then `ksys::clone_handles_begin` (a frame of its own: KT13).
#[inline(never)]
fn clone_begin_section(
    cx: &mut CallCx,
    me: u64,
    a: &[u64; 6],
) -> Result<Option<ksys::CloneRun>, Status> {
    let shared = shared();
    let _ht = htlocks::TableLocks::of_call(shared, me, nr::PROCESS_CLONE_HANDLES, a); // (the source's and the target's, ascending)
    let mut held = AsLocks::of_call(shared, me, nr::PROCESS_CLONE_HANDLES, a);
    let mut mem = crate::vmofam::Session::call();
    let mut machine = calls::KernelMachine::default();
    let mut ctx = ksys::PCtx {
        objs: cx.objs(),
        procs: &shared.procs,
        spaces: &mut held,
        me,
        mem: &mut mem,
        machine: &mut machine,
    };
    ksys::clone_handles_begin(a, &mut ctx)
}

/// One later section of `process_clone_handles`: the two tables of the run, then `ksys::clone_handles_step` (a frame of its own: KT13).
#[inline(never)]
fn clone_step_section(
    cx: &mut CallCx,
    me: u64,
    a: &[u64; 6],
    run: &mut ksys::CloneRun,
) -> Result<bool, Status> {
    let shared = shared();
    // (the processes the first section found, not the caller's handles again: a thread of the caller may have closed them since; a process that ended meanwhile
    // has no record or a marked one, and the step says BAD_STATE)
    let _ht = htlocks::TableLocks::need(shared, run.step_tables());
    let mut held = AsLocks::of_call(shared, me, nr::PROCESS_CLONE_HANDLES, a);
    let mut mem = crate::vmofam::Session::call();
    let mut machine = calls::KernelMachine::default();
    let mut ctx = ksys::PCtx {
        objs: cx.objs(),
        procs: &shared.procs,
        spaces: &mut held,
        me,
        mem: &mut mem,
        machine: &mut machine,
    };
    ksys::clone_handles_step(run, &mut ctx)
}

/// A clone given up because its caller was killed: while the room is made, the target is given back as it was (under its table only).
#[inline(never)]
fn clone_cancel_section(cx: &mut CallCx, me: u64, a: &[u64; 6], run: &ksys::CloneRun) {
    let shared = shared();
    let _ht = htlocks::TableLocks::need(shared, ksys::TableNeed::One(run.processes().1));
    let mut held = AsLocks::of_call(shared, me, nr::PROCESS_CLONE_HANDLES, a);
    let mut mem = crate::vmofam::Session::call();
    let mut machine = calls::KernelMachine::default();
    let mut ctx = ksys::PCtx {
        objs: cx.objs(),
        procs: &shared.procs,
        spaces: &mut held,
        me,
        mem: &mut mem,
        machine: &mut machine,
    };
    ksys::clone_handles_cancel(run, &mut ctx);
}

// ---- the calls of the process table ----

/// `process_self`, `thread_self`, the PROCESS and THREAD topics of `object_get_info` and the name of a process (`ksys::proc_call`).
#[inline(never)]
fn table_call(cx: &mut CallCx, n: usize, a: [u64; 6]) -> Reply {
    if n == nr::OBJECT_GET_INFO && matches!(a[1], abi::info::THREAD | abi::info::PROCESS) {
        thread::charge_running(); // (the CPU time of what runs now, the caller included, is brought up to date before it is read: AB6)
    }
    let me = cx.pid;
    let job = cx.job;
    if n == nr::THREAD_SELF {
        return pinned(|| self_pinned(cx, (me, job), n, a));
    }
    let mut machine = calls::KernelMachine::default();
    if n == nr::OBJECT_SET_NAME {
        machine.set_current(thread::current()); // (handle 0 names the calling thread, OF6)
    }
    let r = pinned(|| table_pinned(cx, (me, job), &mut machine, n, a));
    match machine.label() {
        Some(label) if n == nr::OBJECT_SET_NAME && r.is_ok() => calls::give_label(label),
        _ => r,
    }
}

/// `thread_self` (SGN1): the calling thread's own object and handle, under `HT`. It reaches the thread's record, which `ksys::proc_call`'s context does not
/// have (a frame of its own, KT13).
#[inline(never)]
fn self_pinned(cx: &mut CallCx, (me, job): (u64, JobId), n: usize, a: [u64; 6]) -> Reply {
    let shared = shared();
    let _ht = htlocks::TableLocks::of_call(shared, me, n, &a);
    let Some(p) = shared.procs.get(&me) else {
        return bad(Status::BadState);
    };
    let r = ksys::thread_self(
        &thread::KERNEL_PARTS,
        &mut cx.objs(),
        &p.handles,
        &mut kmem::lazy_jobs(),
        (me, job),
        thread::current(),
    );
    match r {
        Ok(h) => Ok((Some(h), None)),
        Err(e) => bad(e),
    }
}

/// The tables, the CPU times the call may report (before any lock of a space: AB6), the spaces, then the call (a frame of its own, KT13).
#[inline(never)]
fn table_pinned(
    cx: &mut CallCx,
    (me, _job): (u64, JobId),
    machine: &mut calls::KernelMachine,
    n: usize,
    a: [u64; 6],
) -> Reply {
    let shared = shared();
    let _ht = htlocks::TableLocks::of_call(shared, me, n, &a); // (`HT` before `PROC` and `AS`)
    if n == nr::OBJECT_GET_INFO {
        machine.read_cpu(shared, me, a);
        if machine.no_memory() {
            return Err((Status::NoMemory, None, None));
        }
    }
    let mut held = AsLocks::of_call(shared, me, n, &a);
    let mut mem = crate::vmofam::Session::call();
    let mut ctx = ksys::PCtx {
        objs: cx.objs(),
        procs: &shared.procs,
        spaces: &mut held,
        me,
        mem: &mut mem,
        machine,
    };
    match ksys::proc_call(n, a, &mut ctx) {
        Some(r) => r,
        None => bad(Status::BadSyscall),
    }
}
