//! The calls on scheduling limits and on jobs that run with no `OBJ0` (OLF4): a job's per-job lock, an epoch pin for what is looked up, one step at
//! a time with a preemption point between two.

use super::call::CallCx;
use super::calls::bad;
use super::proccalls::pinned;
use super::*;
use abi::status::Status;
use abi::Handle;
use kcore::job::JobId;

/// `thread_set_sched(thread, priority, flags)` (P28): the maximum is read with the generation of the job's limits, the priority set, and the
/// generation read again: a `job_set_sched` that moved it meanwhile may have walked the thread table before the priority was set, so it is capped
/// here.
#[inline(never)]
pub(super) fn thread_set_sched(cx: &mut CallCx, a: [u64; 6]) -> Reply {
    let me = cx.pid;
    let current = thread::current();
    pinned(|| -> Result<(), Status> {
        let shared = shared();
        let t = ksys::thread_set_sched_target(
            &shared.reg,
            &shared.procs,
            &mut kmem::lazy_jobs(),
            me,
            shared.parts,
            current,
            a,
        )?;
        // (an atomic of the thread's own part: no lock)
        shared.with_part(t.tid, |p| {
            p.sched_flags
                .store(t.flags, core::sync::atomic::Ordering::Relaxed)
        });
        thread::set_priority(t.tid, t.prio);
        held_to_maximum(t);
        Ok(())
    })
    .map_err(|e| (e, None, None))?;
    Ok((None, None))
}

/// The second look of `thread_set_sched`, for as long as the generation moves (a frame of its own: KT13).
#[inline(never)]
fn held_to_maximum(t: ksys::SchedTarget) {
    let mut seen = t.gen;
    while let Some((max, gen)) = kmem::jobs().jobs().max_prio_gen(t.job) {
        if gen == seen {
            break;
        }
        seen = gen;
        if t.prio > max {
            thread::set_priority(t.tid, max);
        }
    }
}

/// `job_set_sched(job, max_prio, rt_budget_ns, cpu_weight)`: needs SET_LIMITS. No value may exceed the parent job's; lowering `max_prio` lowers the
/// base priority of every thread in the job and below that is above it (PR1).
#[inline(never)]
pub(super) fn job_set_sched(cx: &mut CallCx, a: [u64; 6]) -> Reply {
    let me = cx.pid;
    let (job, limits) = pinned(|| {
        let shared = shared();
        ksys::job_set_sched_own(&shared.reg, &shared.procs, &mut kmem::lazy_jobs(), me, a)
    })
    .map_err(|e: Status| (e, None, None))?;
    clamp_below(job, limits);
    cap_priorities(job);
    Ok((None, None))
}

/// The limits of every job below `job` clamped to `limits` (PR1) and their real-time budgets mirrored into the CPU accounting table (the job's own too), the jobs found
/// through the child lists and no more than `kcore::job::JOB_WALK_BUDGET` of them a step (KLIM12, KW1): a preemption point between steps, each step in a pin of its
/// own, none inside one. The walk holds a use of the job it stands on between steps, so the jobs it has not reached cannot be freed under it. The cost follows the
/// subtree whose limits this call changes, never the number of jobs, and no lock is held across a step (the ordering argument is `Jobs::clamp_below_step`'s).
#[inline(never)]
fn clamp_below(job: JobId, limits: kcore::job::SchedLimits) {
    let mut walk = pinned(|| {
        let mut guard = kmem::jobs();
        let jobs = guard.jobs();
        thread::job_sched().sync_budget(jobs, job);
        jobs.walk(job)
    });
    loop {
        let more = pinned(|| {
            let mut guard = kmem::jobs();
            let jobs = guard.jobs();
            jobs.clamp_below_step(&mut walk, limits, kcore::job::JOB_WALK_BUDGET, |j| {
                thread::job_sched().sync_budget(jobs, j)
            })
        });
        if !more {
            return;
        }
        irq::window();
    }
}

/// The threads of `job` and everything below it held to the maximum their own job now allows: the thread table a shard at a time under a pin, with
/// no lock, and a preemption point between two shards. Nothing is collected, so it cannot fail for want of memory (T248). A thread made after its
/// shard was looked at is capped at its first run.
#[inline(never)]
fn cap_priorities(job: JobId) {
    for shard in 0..thread::shards() {
        thread::each_user_part_in(shard, |tid, p| cap_one(job, tid, p.pid()));
        irq::window();
    }
}

/// One thread of [`cap_priorities`], inside its pin (a thread's process is immutable, and a process's job).
#[inline(never)]
fn cap_one(job: JobId, tid: kcore::sched::Tid, pid: u64) {
    let max = {
        let mut guard = kmem::jobs();
        let jobs = guard.jobs();
        let Some(pj) = shared().procs.get(&pid).map(|p| p.job) else {
            return;
        };
        match jobs.sched(pj) {
            Some(l) if jobs.is_within(pj, job) => l.max_prio,
            _ => return,
        }
    };
    if thread::priority_of(tid).is_some_and(|now| now > max) {
        thread::set_priority(tid, max);
    }
}

/// `job_kill(job, code)`: end every process in the job and its descendants with exit code `code` and forbid new processes and threads there (their
/// limits become 0). Needs KILL. A caller inside the job ends too, last.
#[inline(never)]
pub(super) fn job_kill(cx: &mut CallCx, a: [u64; 6]) -> Reply {
    let (me, code) = (cx.pid, a[1] as i32);
    let (mut walk, me_inside) = pinned(|| {
        let shared = shared();
        let (walk, me_inside) = ksys::job_kill_begin(
            &shared.reg,
            &shared.procs,
            &mut kmem::lazy_jobs(),
            me,
            Handle(a[0]),
        )?;
        // (OLF1: `process_create` runs beside this walk: one that charged before the limits went to 0 sees this mark when its process is in the job)
        kmem::job_heads().note_kill(walk.target(), code);
        Ok((walk, me_inside))
    })
    .map_err(|e: Status| (e, None, None))?;
    // (a cursor on the job and the process id, one victim per step (LGS3): no list is made, so nothing here can be refused for want of memory,
    // and a step costs the same however many other processes exist. The handle is looked at again at every step: the caller's other threads can
    // close it, and a job id is reused once its job is gone. The loop runs to the walk's end, which gives back the use of the job it stands on)
    while let Some(pid) = pinned(|| {
        let shared = shared();
        ksys::job_kill_next(
            &shared.reg,
            &shared.procs,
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
        // (the mark ends this thread on its way out of the call, with the kill's code, after the call has given its context back)
        request_kill(me, code);
    }
    Ok((None, None))
}

/// `hart_set_online(resource, index, online)`, `hart_info(resource, index)` (PM1) and `system_suspend(resource)`: the resource is looked up with no
/// lock, and no lock is held while the call waits for the hart (its displaced threads need their run queues).
#[inline(never)]
pub(super) fn hart_call(cx: &mut CallCx, n: usize, a: [u64; 6]) -> Reply {
    let me = cx.pid;
    pinned(|| -> Result<(), Status> {
        let shared = shared();
        let p = shared.procs.get(&me).ok_or(Status::BadState)?;
        ipc::resource_of(&shared.reg, &p.handles, Handle(a[0]))?;
        Ok(())
    })
    .map_err(|e| (e, None, None))?;
    if n == nr::SYSTEM_SUSPEND {
        // (PM3: with no system-suspend extension nothing is done; with it, the kernel still cannot stop its harts for the firmware, T229)
        return bad(Status::NotSupported);
    }
    if n == nr::HART_INFO {
        return match thread::hart_state_of(a[1]) {
            Some(st) => Ok((Some(st), None)),
            None => bad(Status::InvalidArgs),
        };
    }
    if a[2] > 1 {
        return bad(Status::InvalidArgs);
    }
    match thread::hart_set_online(a[1], a[2] == 1) {
        Ok(()) => Ok((None, None)),
        Err(e) => bad(e),
    }
}
