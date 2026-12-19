//! The decisions of the calls that end, stop or reschedule processes and threads (TS3b/c): which process, thread or job a handle
//! names and whether the caller may, and the state changes that belong to the tables. What the machine then does (waking threads,
//! kicking harts, tearing a process down, setting a priority) stays in the kernel; each function returns what it must do.

use abi::rights::{JobRights, ProcessRights, Rights};
use abi::status::Status;
use abi::Handle;
use kcore::ipc::{self, Kobjs};
use kcore::job::{JobId, JobsAt, SchedError, SchedLimits};
use kcore::sched::Tid;

/// `process_kill`: the pid to end. A process that has ended (or is gone) is BAD_STATE.
pub fn kill_target(
    objs: &kcore::object::Registry<kcore::ipc::KObj>,
    procs: &crate::ProcTable,
    me: u64,
    ph: Handle,
) -> Result<u64, Status> {
    let caller = procs.get(&me).ok_or(Status::BadState)?;
    let (_, tpid, terminated, _) = ipc::process_of(objs, &caller.handles, ph, ProcessRights::KILL)?;
    if terminated || !procs.contains_key(&tpid) {
        return Err(Status::BadState);
    }
    Ok(tpid)
}

/// `process_suspend` / `process_resume`: set the stopped flag of the target (and of its object) and return its pid. An ended or
/// killed process is BAD_STATE. The caller moves the process's attention word and, to stop, kicks the harts that run its threads.
pub fn stop_target(
    objs: &mut Kobjs,
    procs: &crate::ProcTable,
    me: u64,
    ph: Handle,
    stop: bool,
) -> Result<u64, Status> {
    let caller = procs.get(&me).ok_or(Status::BadState)?;
    let (_, tpid, terminated, _) =
        ipc::process_of(objs, &caller.handles, ph, ProcessRights::SUSPEND)?;
    let target = procs.get(&tpid).ok_or(Status::BadState)?;
    if terminated || target.exit_code().is_some() || target.killed().is_some() {
        return Err(Status::BadState);
    }
    let mark = || target.aspace.life().set_stopped(stop);
    match target.obj() {
        Some(obj) => ipc::process_set_stopped(objs, obj, stop, &mark),
        None => mark(),
    }
    Ok(tpid)
}

/// `job_kill`, the first step: forbid new processes and threads in the job (their limits become 0, in one take of the job's lock). Returns a walk of
/// the job's subtree (`kcore::job::Walk`, holding a use of the job it stands on) and whether the caller is inside it (and so ends last). The victims
/// are then taken one at a time with `job_kill_next`: nothing is collected, so the call cannot fail for want of memory (T248).
pub fn job_kill_begin(
    objs: &kcore::object::Registry<kcore::ipc::KObj>,
    procs: &crate::ProcTable,
    jobs: &mut dyn JobsAt,
    me: u64,
    jh: Handle,
) -> Result<(kcore::job::Walk, bool), Status> {
    let caller = procs.get(&me).ok_or(Status::BadState)?;
    let job = ipc::job_of(objs, &caller.handles, jh, JobRights::KILL)?;
    // (the job's lock after the handle's: OBJ comes before JOB)
    jobs.at(|jl| {
        jl.forbid_new(job).map_err(|_| Status::BadState)?;
        let me_inside = procs.get(&me).is_some_and(|p| jl.is_within(p.job, job));
        Ok((jl.walk(job), me_inside))
    })
}

/// The next process inside the walk's job (and below it) other than `me`, by the walk's cursor (the job and the process id: ids are never reused, so
/// the cursor survives the teardown each kill may start; `Jobs::walk_next`, LGS3): a step costs the same however many other processes exist. `None`
/// at the walk's end, **or when `jh` no longer names the job with KILL for the caller** (job ids are reused once a job is gone, so the loop must not
/// outlive the caller's authority); either way the walk has given its use back.
pub fn job_kill_next(
    objs: &kcore::object::Registry<kcore::ipc::KObj>,
    procs: &crate::ProcTable,
    jobs: &mut dyn JobsAt,
    me: u64,
    jh: Handle,
    walk: &mut kcore::job::Walk,
) -> Option<u64> {
    let job = walk.target();
    let authority = procs.get(&me).is_some_and(|caller| {
        ipc::job_of(objs, &caller.handles, jh, JobRights::KILL).ok() == Some(job)
    });
    jobs.at(|jl| {
        if !authority {
            jl.walk_end(walk);
            return None;
        }
        // (one job's lock per step: at most one step past the caller's own id)
        let next = jl.walk_next(walk)?;
        if next != me {
            return Some(next);
        }
        jl.walk_next(walk)
    })
}

/// The kernel thread behind a thread handle with `need`, and the process it belongs to. Handle 0 is the calling thread.
pub fn thread_target(
    objs: &kcore::object::Registry<kcore::ipc::KObj>,
    procs: &crate::ProcTable,
    dir: &dyn crate::PartDir,
    me: u64,
    current: Tid,
    h: u64,
    need: Rights,
) -> Result<(Tid, u64), Status> {
    if h == 0 {
        return Ok((current, me));
    }
    let caller = procs.get(&me).ok_or(Status::BadState)?;
    let handle = Handle(h);
    let (_, found) = ipc::resolve_with(
        objs,
        &caller.handles,
        handle,
        Some(abi::info::kind::THREAD),
        need,
        |o| match o {
            ipc::KObj::Thread(t) => Some((t.pid, t.tid)),
            _ => None,
        },
    )?;
    let (pid, tid) = found.ok_or(Status::WrongType)?;
    // (live: its record is in the table with its user part, made by its spawner, of this process, and it has not ended: an epoch lookup, no lock and no read of
    // the process's set, TTB3)
    let tid = tid.filter(|t| crate::part::with_part(dir, *t, |p| p.pid() == pid) == Some(true));
    match tid {
        Some(t) => Ok((t, pid)),
        None => Err(Status::BadState), // the thread has ended (or never started)
    }
}

/// What `thread_set_sched` is to do, checked against the maximum of the thread's process's job as it was at generation `gen` of the job's scheduling
/// limits (P28: the caller sets the priority, then looks again if the generation moved).
#[derive(Debug, PartialEq, Eq, Clone, Copy)]
pub struct SchedTarget {
    pub tid: Tid,
    /// The base priority to set; 0: keep it (and the round-robin bit), a call that sets the slack alone.
    pub prio: u8,
    /// The round-robin bit to set with a priority (`abi::sched_flags::ROUND_ROBIN`; the bits that are not it are not kept).
    pub flags: u8,
    /// The timer slack to set (0: the one the thread was made with); `None`: keep it.
    pub slack: Option<u64>,
    pub job: JobId,
    pub gen: u64,
}

/// `thread_set_sched(thread, priority, flags, slack)`: validate and name the thread, with the priority, flags and slack to set. The priority may
/// not exceed the thread's job's `max_prio`. Priority 0 is allowed only with `SLACK` (T363, VID6) and then keeps the base priority and the round-robin bit, so
/// a program sets its slack alone; `ROUND_ROBIN` with priority 0 is INVALID_ARGS; `a3` is read only with `SLACK`, and `u64::MAX` there is INVALID_ARGS.
pub fn thread_set_sched_target(
    objs: &kcore::object::Registry<kcore::ipc::KObj>,
    procs: &crate::ProcTable,
    jobs: &mut dyn JobsAt,
    me: u64,
    dir: &dyn crate::PartDir,
    current: Tid,
    a: [u64; 6],
) -> Result<SchedTarget, Status> {
    use abi::sched_flags::{ROUND_ROBIN, SLACK};
    let (prio, flags) = (a[1], a[2]);
    let slack = (flags & SLACK != 0).then_some(a[3]);
    let keeps_priority = prio == 0;
    if prio > 63
        || flags & !(ROUND_ROBIN | SLACK) != 0
        || slack == Some(u64::MAX)
        || (keeps_priority && (slack.is_none() || flags & ROUND_ROBIN != 0))
    {
        return Err(Status::InvalidArgs);
    }
    let (tid, pid) = thread_target(objs, procs, dir, me, current, a[0], Rights::MANAGE)?;
    let job = procs.get(&pid).ok_or(Status::BadState)?.job;
    let (max, gen) = jobs.at(|jl| jl.max_prio_gen(job)).ok_or(Status::BadState)?;
    if prio as u8 > max {
        return Err(Status::AccessDenied);
    }
    Ok(SchedTarget {
        tid,
        prio: prio as u8,
        flags: (flags & ROUND_ROBIN) as u8,
        slack,
        job,
        gen,
    })
}

/// `job_set_sched(job, max_prio, rt_budget_ns, cpu_weight)`: needs SET_LIMITS; no value may exceed the parent job's. Sets the job's
/// scheduling limits and **clamps every job below it in one go** (the host tests' form; the kernel's is [`job_set_sched_own`] and the sliced clamp that follows it).
/// Returns the job (the caller then lowers the priorities of its threads above the new maximum).
pub fn job_set_sched(
    objs: &kcore::object::Registry<kcore::ipc::KObj>,
    procs: &crate::ProcTable,
    jobs: &mut dyn JobsAt,
    me: u64,
    a: [u64; 6],
) -> Result<JobId, Status> {
    let (job, limits) = job_set_sched_own(objs, procs, jobs, me, a)?;
    jobs.at(|jl| {
        let mut w = jl.walk(job);
        while jl.clamp_below_step(&mut w, limits, usize::MAX, |_| {}) {}
    });
    Ok(job)
}

/// Threads a batch of [`live_batch`] holds (T375): one section reads no more.
pub const CAP_BATCH: usize = 16;

/// The next batch of `p`'s live threads after `after` (a range read of `Process::live_tids`, its `PROC` taken alone and let go before this returns, as `wake_threads_of`
/// reads it): the ids, and how many there are (`CAP_BATCH` or fewer; fewer is the last batch). Nothing is allocated. T375: `job_set_sched` finds a job's threads through
/// its processes' sets, never by a walk of the thread table.
pub fn live_batch(p: &crate::Process, after: Tid) -> ([Tid; CAP_BATCH], usize) {
    let mut batch = [0; CAP_BATCH];
    let mut n: usize = 0;
    for (slot, &t) in batch.iter_mut().zip(p.lock().live_tids.range((
        core::ops::Bound::Excluded(after),
        core::ops::Bound::Unbounded,
    ))) {
        *slot = t;
        n = n.saturating_add(1);
    }
    (batch, n)
}

/// The whole of `job_set_sched`'s thread cap in one go (the host tests' form; the kernel's loop has a preemption point between steps and between batches): the clamp of the
/// jobs below `job` and, for every process the same walk gives, `cap(tid, max_prio)` on each (`budget` jobs a step: the tests run it small) of its live threads, with `max_prio` the maximum of the process's job.
pub fn job_cap_threads(
    procs: &crate::ProcTable,
    jobs: &mut dyn JobsAt,
    job: JobId,
    limits: SchedLimits,
    budget: usize,
    mut cap: impl FnMut(Tid, u8),
) {
    jobs.at(|jl| {
        let mut w = jl.walk(job);
        loop {
            match jl.sched_walk_step(&mut w, limits, budget, |_| {}) {
                kcore::job::SchedStep::Process { pid, max_prio, .. } => {
                    let mut after = 0;
                    while let Some(p) = procs.get(&pid) {
                        let (batch, n) = live_batch(p, after);
                        let Some(got) = batch.get(..n) else { break };
                        for &t in got {
                            cap(t, max_prio);
                        }
                        match got.last() {
                            Some(&t) if n == CAP_BATCH => after = t,
                            _ => break,
                        }
                    }
                }
                kcore::job::SchedStep::More => {}
                kcore::job::SchedStep::End => break,
            }
        }
    });
}

/// The first half of `job_set_sched` (KLIM12): the arguments and the handle checked, the job's own limits set. Returns the job and the limits, which the caller
/// clamps the jobs below to and caps the threads of ([`kcore::job::Jobs::sched_walk_step`]), in steps with a preemption point between them.
pub fn job_set_sched_own(
    objs: &kcore::object::Registry<kcore::ipc::KObj>,
    procs: &crate::ProcTable,
    jobs: &mut dyn JobsAt,
    me: u64,
    a: [u64; 6],
) -> Result<(JobId, SchedLimits), Status> {
    // (every argument error before the handle's: the ranges `Jobs::set_sched` enforces again, checked here first, T150)
    if !(1..=63).contains(&a[1]) || !(1..=65536).contains(&a[3]) || a[2] > kcore::job::RT_WINDOW_NS
    {
        return Err(Status::InvalidArgs);
    }
    let caller = procs.get(&me).ok_or(Status::BadState)?;
    let job = ipc::job_of(objs, &caller.handles, Handle(a[0]), JobRights::SET_LIMITS)?;
    let limits = SchedLimits {
        max_prio: a[1] as u8,
        rt_budget: a[2],
        cpu_weight: a[3] as u32,
    };
    jobs.at(|jl| jl.set_sched_own(job, limits))
        .map_err(|e| match e {
            SchedError::NoSuchJob => Status::BadState,
            SchedError::AboveParent => Status::AccessDenied,
            SchedError::Invalid => Status::InvalidArgs,
        })?;
    Ok((job, limits))
}
