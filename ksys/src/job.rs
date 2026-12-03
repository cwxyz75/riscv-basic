//! The job calls that need only the caller's handles and the ledger (TS3b): `job_create`, `job_set_limits`, `job_info`. (`job_kill`
//! and `job_set_sched` act on processes and threads and stay in the kernel.) The two that read a limits record from user memory
//! (`job_create`, `job_set_limits`) run over the whole context (`job_call`); the rest touch the ledger alone (`job_ledger_call`, T304).

use crate::{Ctx, JobCtx, Reply};
use abi::rights::{JobRights, Rights};
use abi::status::Status;
use abi::syscall as nr;
use abi::Handle;
use kcore::ipc;
use kcore::job::{IoResource, JobError, Limits, Resource, UNLIMITED};
use kcore::pagetable::PhysMem;
use kcore::usercopy::read_versioned_in;

/// What a failed ledger call looks like to a program (OD188): running into a limit of the job or of an ancestor is QUOTA, the system-wide
/// backstop on jobs NO_MEMORY, a job that is gone a bad state (`JobError::status`).
pub fn job_status(e: JobError) -> Status {
    e.status()
}

/// Read the limits record (AC3, SYSCALLS.md "Versioned records") of `size` bytes at `ptr`: words 0 to 7 are processes, threads, pages, jobs, objects, ipc bytes
/// (`u64::MAX` means none), kernel bytes (`u64::MAX` none, 0 the default of an eighth of the page limit, OD213 (8)) and large pages (`u64::MAX` none of its own, 0 no
/// large pages, T318); word 8 is the mask of which of the next three the record sets (a bit the kernel does not know is INVALID_ARGS), words 9 to 11 the region
/// limit and the two I/O limits, word 12 the job's own creation-policy mask (AC4, `abi::deny`). A field the record does not set, or a short record does not reach,
/// is no limit of the job's own (and a zero mask).
#[allow(
    clippy::arithmetic_side_effects,
    clippy::expect_used,
    clippy::indexing_slicing
)]
// INVARIANT: `read_versioned_in` returns exactly `abi::job_limits::BYTES` (104) bytes, read at word indices 0 to 12, so the slices are inside it and `try_into` of eight bytes cannot fail
#[inline(never)]
fn read_limits<M: PhysMem>(c: &mut Ctx<'_, M>, ptr: u64, size: u64) -> Result<Limits, Status> {
    use abi::job_limits as jl;
    const _: () = assert!(jl::WORDS == 13 && jl::V1_WORDS == 8 && jl::DENY_WORD == 12);
    let raw = read_versioned_in(c.aspace, &mut *c.mem, ptr, size, jl::MIN_BYTES, jl::BYTES)?;
    let w = |i: usize| u64::from_le_bytes(raw[i * 8..i * 8 + 8].try_into().expect("8 bytes"));
    let set = w(8);
    // (a bit of `set` or of the creation-policy mask the kernel does not know is INVALID_ARGS, AC4)
    if set & !jl::SET_KNOWN != 0 || w(jl::DENY_WORD) & !abi::deny::KNOWN != 0 {
        return Err(Status::InvalidArgs);
    }
    let own = |bit: u64, word: usize| if set & bit != 0 { w(word) } else { UNLIMITED };
    Ok(Limits {
        processes: w(0),
        threads: w(1),
        pages: w(2),
        jobs: w(3),
        objects: w(4),
        ipc_bytes: w(5),
        kernel_bytes: w(6),
        large_pages: w(7),
        regions: own(jl::REGIONS, 9),
        io_pages: own(jl::IO_PAGES, 10),
        io_vectors: own(jl::IO_VECTORS, 11),
        deny: w(jl::DENY_WORD),
    })
}

/// `None`: `n` is not one of these calls. Each call is a frame of its own (KT13): this one only routes.
pub fn job_call<M: PhysMem>(n: usize, a: [u64; 6], c: &mut Ctx<'_, M>) -> Option<Reply> {
    let a = &a;
    let r = match n {
        nr::JOB_CREATE => job_create(a, c),
        nr::JOB_SET_LIMITS => job_set_limits(a, c).map(|()| (None, None)),
        _ => return None,
    };
    Some(r.map_err(|s| (s, None, None)))
}

/// The job calls over the ledger alone (T304): `job_info`, `job_set_nonpaged` (`crate::ledger_call_of` decodes only these as `LedgerCall::Job`).
pub fn job_ledger_call(n: usize, a: &[u64; 6], c: &mut JobCtx<'_>) -> Reply {
    let r = match n {
        nr::JOB_INFO => job_info(a, c),
        nr::JOB_SET_NONPAGED => job_set_nonpaged(a, c).map(|()| (None, None)),
        // (not reached: see above)
        _ => Err(Status::BadSyscall),
    };
    r.map_err(|s| (s, None, None))
}

/// `job_create(parent, limits, size) -> handle`: a child job of the job `parent` (needs MANAGE) with the limits record of `size` bytes at `limits`
/// (`read_limits`). The child can never use more than any ancestor allows, whatever its own limits say. The handle is checked before the record is read.
#[inline(never)]
fn job_create<M: PhysMem>(
    a: &[u64; 6],
    c: &mut Ctx<'_, M>,
) -> Result<(Option<u64>, Option<u64>), Status> {
    // credits of objects destroyed since the last charge come first: a job that has just closed its children must be able
    // to make another at once
    ipc::settle(c.objs, c.mem.jobs());
    let parent = ipc::job_of(c.objs, c.handles, Handle(a[0]), Rights::MANAGE)?;
    let limits = read_limits(c, a[1], a[2])?;
    // (AC4: the new job and its object are charged to the parent, the job the call names; the parent's policy says whether it may have a child: ACCESS_DENIED
    // with nothing charged or made)
    c.mem
        .jobs()
        .admit(parent, abi::deny::JOB)
        .map_err(job_status)?;
    job_make(c, parent, limits)
}

/// `job_create` once its limits are read: the job, its scheduling slot, and its object and the caller's handle. A frame of its own (KT13).
#[inline(never)]
fn job_make<M: PhysMem>(
    c: &mut Ctx<'_, M>,
    parent: kcore::job::JobId,
    limits: Limits,
) -> Result<(Option<u64>, Option<u64>), Status> {
    let id = c.mem.jobs().create(parent, limits).map_err(job_status)?;
    c.job_sched.reset(id.index()); // (the slot may have been used before)
    c.job_sched.sync_budgets(c.mem.jobs());
    match ipc::job_object_create(
        c.objs,
        c.handles,
        id,
        Rights::JOB,
        &mut ipc::Quota {
            jobs: c.mem.jobs(),
            job: Some(parent),
        },
    ) {
        Ok(h) => Ok((Some(h.0), None)),
        Err(x) => {
            c.mem.jobs().release(id);
            Err(x)
        }
    }
}

/// `job_set_nonpaged(swap, job)` (T323, OD253): set the job's NONPAGED flag. `swap` must be a swap resource handle with MANAGE (BAD_HANDLE, WRONG_TYPE,
/// ACCESS_DENIED: the root resource is not one), `job` a job handle with SET_LIMITS. The flag is the job's own and is never cleared; a job is NONPAGED
/// while it or any ancestor has it set. The handles are checked in that order, and nothing changes on an error; setting it again changes nothing.
#[inline(never)]
fn job_set_nonpaged(a: &[u64; 6], c: &mut JobCtx<'_>) -> Result<(), Status> {
    ipc::swap_of(c.o.objs, c.o.handles, Handle(a[0]))?;
    let job = ipc::job_of(c.o.objs, c.o.handles, Handle(a[1]), JobRights::SET_LIMITS)?;
    c.jobs.set_nonpaged(job).map_err(job_status)
}

/// `job_set_limits(job, limits, size)`: the limits record of `size` bytes at `limits` (`read_limits`) replaces every limit the job has of its own, the region
/// limit and the two I/O limits with the rest; the handle is checked before the record is read (BAD_HANDLE before a bad pointer). Usage above a new limit
/// is not undone (later charges fail until it is back under).
#[inline(never)]
fn job_set_limits<M: PhysMem>(a: &[u64; 6], c: &mut Ctx<'_, M>) -> Result<(), Status> {
    let job = ipc::job_of(c.objs, c.handles, Handle(a[0]), JobRights::SET_LIMITS)?;
    let limits = read_limits(c, a[1], a[2])?;
    c.mem.jobs().set_limits(job, limits).map_err(job_status)
}

/// `job_info(job, which) -> used, limit` for `which` 0 processes, 1 threads, 2 pages, 3 jobs, 4 objects, 5 ipc bytes (everything in the job and
/// below it), 14 the pages of LARGE VMOs (T318), 15 NONPAGED (T323), 6 the scheduling limits, 7 the processors, 8 kernel bytes, 9 and 10 the CPU time, 11 the region limit, 12 and 13 the I/O usage.
/// Needs INSPECT.
#[inline(never)]
fn job_info(a: &[u64; 6], c: &mut JobCtx<'_>) -> Result<(Option<u64>, Option<u64>), Status> {
    let job = ipc::job_of(c.o.objs, c.o.handles, Handle(a[0]), Rights::INSPECT)?;
    // (T308: the credits of objects destroyed since the last charge are applied first, so a reading after an event that ends something, a
    // process's TERMINATED or its job's NO_PROCESSES, is exact and waits for no later charge to settle it)
    ipc::settle(c.o.objs, c.jobs);
    let res = match a[1] {
        0 => Resource::Processes,
        1 => Resource::Threads,
        2 => Resource::Pages,
        3 => Resource::Jobs,
        4 => Resource::Objects,
        5 => Resource::IpcBytes,
        // 8: kernel memory in bytes (MM5), its limit the job's own or an eighth of the page limit (OD213 (8))
        8 => Resource::KernelBytes,
        // 14 (T318): the pages of LARGE VMOs the job and those below it hold, and the job's own limit
        14 => Resource::LargePages,
        // 15 (T323): NONPAGED: `used` 1 when the job is NONPAGED (its own flag or an ancestor's), `limit` 1 when it is its own flag
        15 => {
            let own = c.jobs.is_nonpaged_own(job);
            return Ok((
                Some(u64::from(c.jobs.is_nonpaged(job))),
                Some(u64::from(own)),
            ));
        }
        _ => return job_info_other(a[1], job, c),
    };
    let (used, limit) = reading(c.jobs, job, res)?;
    Ok((Some(used), Some(limit)))
}

/// A ledger resource's use and limit for `job_info` (a frame of its own: the usage and limits records are copied out, KT13).
#[inline(never)]
fn reading(
    jobs: &kcore::job::Jobs,
    job: kcore::job::JobId,
    res: Resource,
) -> Result<(u64, u64), Status> {
    let used = jobs.usage(job).ok_or(Status::BadState)?.get(res);
    let limits = jobs.limits(job).ok_or(Status::BadState)?;
    Ok((
        used,
        match res {
            Resource::Processes => limits.processes,
            Resource::Threads => limits.threads,
            Resource::Pages => limits.pages,
            Resource::Jobs => limits.jobs,
            Resource::Objects => limits.objects,
            Resource::IpcBytes => limits.ipc_bytes,
            Resource::KernelBytes => limits.effective(Resource::KernelBytes),
            Resource::LargePages => limits.large_pages,
        },
    ))
}

/// `job_info`'s answers that are not a ledger resource (`which` 6, 7 and 9 to 13; anything else is INVALID_ARGS).
#[inline(never)]
fn job_info_other(
    which: u64,
    job: kcore::job::JobId,
    c: &mut JobCtx<'_>,
) -> Result<(Option<u64>, Option<u64>), Status> {
    match which {
        // 6: the job's scheduling limits: `max_prio` and `rt_budget` (nanoseconds per 100 ms window)
        6 => {
            let s = c.jobs.sched(job).ok_or(Status::BadState)?;
            Ok((Some(u64::from(s.max_prio)), Some(s.rt_budget)))
        }
        // 7: the processors a job's threads may run on: every hart that is online (there is no affinity yet), the count
        // in both `a1` and `a2` (UV6: what `/proc/cpuinfo` and `nproc` report)
        7 => Ok((Some(c.harts_online), Some(c.harts_online))),
        // 9 (SCHED-SMP-SPEC 4.5, 4.10): the real-time CPU nanoseconds this job's threads have run in the current 100 ms window, and the
        // job's budget per window (accounted, not enforced). The spec's 7 and 8 were taken by UV6 and MM5 before this call was built.
        9 => {
            let s = c.jobs.sched(job).ok_or(Status::BadState)?;
            Ok((
                Some(c.job_sched.rt_used(job.index(), (c.clock)())),
                Some(s.rt_budget),
            ))
        }
        // 10: CPU nanoseconds run by the threads of this job and of the jobs below it (jobs already freed are not counted); no limit (0)
        10 => Ok((Some(cpu_below(job, c)), Some(0))),
        // 11 (PL8): the most regions one address space of this job's processes may hold: the effective limit (the smallest along the ancestors, at most
        // `MAX_REGIONS`) in both `a1` and `a2`
        11 => {
            let l = c
                .jobs
                .region_limit(job)
                .min(abi::limits::MAX_REGIONS as u64);
            Ok((Some(l), Some(l)))
        }
        // 12 and 13 (IOMMU-SPEC 5.3): I/O-mapped pages and interrupt vectors of the job's device domains and of those below it,
        // and the effective limit (the smallest along the ancestors; `u64::MAX`: none)
        12 => io_info(job, IoResource::MappedPages, c),
        13 => io_info(job, IoResource::Vectors, c),
        _ => Err(Status::InvalidArgs),
    }
}

/// CPU nanoseconds run by the threads of `job` and of the jobs below it (`job_info` 10).
#[inline(never)]
fn cpu_below(job: kcore::job::JobId, c: &mut JobCtx<'_>) -> u64 {
    let mut sum = 0u64;
    c.jobs.for_each_live(|j| {
        if c.jobs.is_within(j, job) {
            sum = sum.saturating_add(c.job_sched.cpu(j.index()));
        }
    });
    sum
}

/// `job_info` 12 and 13: the I/O usage `r` of `job` and of those below it, and its effective limit.
#[inline(never)]
fn io_info(
    job: kcore::job::JobId,
    r: IoResource,
    c: &mut JobCtx<'_>,
) -> Result<(Option<u64>, Option<u64>), Status> {
    let used = c.jobs.io_usage(job, r).ok_or(Status::BadState)?;
    Ok((Some(used), Some(c.jobs.io_limit(job, r))))
}
