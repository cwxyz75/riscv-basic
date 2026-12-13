//! The job calls that need only the caller's handles and the ledger (TS3b): `job_create`, `job_set_limits`, `job_set_nonpaged` (the JOB topic of `object_get_info` is `crate::info`'s). (`job_kill`
//! and `job_set_sched` act on processes and threads and stay in the kernel.) The two that read a limits record from user memory
//! (`job_create`, `job_set_limits`) run over the whole context (`job_call`); the rest touch the ledger alone (`job_ledger_call`, T304).

use crate::{Ctx, JobCtx, Reply};
use abi::rights::{JobRights, Rights};
use abi::status::Status;
use abi::syscall as nr;
use abi::Handle;
use kcore::ipc;
use kcore::job::{JobError, Limits, UNLIMITED};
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

/// The job calls over the ledger alone (T304): `job_set_nonpaged` (`crate::ledger_call_of` decodes only it as `LedgerCall::Job`).
pub fn job_ledger_call(n: usize, a: &[u64; 6], c: &mut JobCtx<'_>) -> Reply {
    let r = match n {
        nr::JOB_SET_NONPAGED => job_set_nonpaged(a, c).map(|()| (None, None)),
        // (not reached: see above)
        _ => Err(Status::BadSyscall),
    };
    r.map_err(|s| (s, None, None))
}

/// `job_create(parent, limits, size) -> handle`: a child job of the job `parent` (needs MANAGE) with the limits record of `size` bytes at `limits`
/// (`read_limits`). The child can never use more than any ancestor allows, whatever its own limits say. The handle is checked before the record is read.
/// The new job's object counts in its parent's `direct` (JBO1) from the admission, right after the handle's resolution, to its destruction; every
/// refusal after the admission gives the count back.
#[inline(never)]
fn job_create<M: PhysMem>(
    a: &[u64; 6],
    c: &mut Ctx<'_, M>,
) -> Result<(Option<u64>, Option<u64>), Status> {
    let parent = ipc::job_of(&c.objs, &c.handles, Handle(a[0]), Rights::MANAGE)?;
    // (JBO1: the child's object counts in the parent from here; the caller's `HT` holds the parent's handle, so its object is alive for the reference)
    ipc::job_direct_up(&mut c.objs, c.mem.ledger().heads(), parent)?;
    let r = job_admit_make(a, c, parent);
    if r.is_err() {
        ipc::job_direct_down(&mut c.objs, c.mem.ledger().heads(), parent);
    }
    r
}

/// `job_create` after the admission's count: the limits read, the policy asked, the job and its object made. A frame of its own (KT13).
#[inline(never)]
fn job_admit_make<M: PhysMem>(
    a: &[u64; 6],
    c: &mut Ctx<'_, M>,
    parent: kcore::job::JobId,
) -> Result<(Option<u64>, Option<u64>), Status> {
    let limits = read_limits(c, a[1], a[2])?;
    // (AC4: the new job and its object are charged to the parent, the job the call names; the parent's policy says whether it may have a child: ACCESS_DENIED
    // with nothing charged or made)
    let payer = c
        .mem
        .ledger()
        .at(|j| j.admit(parent, abi::deny::JOB))
        .map_err(job_status)?;
    job_make(c, payer, limits)
}

/// `job_create` once its limits are read: the job, its scheduling slot, and its object and the caller's handle. A frame of its own (KT13).
#[inline(never)]
fn job_make<M: PhysMem>(
    c: &mut Ctx<'_, M>,
    payer: kcore::job::Payer,
    limits: Limits,
) -> Result<(Option<u64>, Option<u64>), Status> {
    let id = c
        .mem
        .ledger()
        .at(|j| j.create(payer.job(), limits))
        .map_err(job_status)?;
    c.job_sched.reset(id.index()); // (the slot may have been used before)
    c.mem.ledger().at(|j| c.job_sched.sync_budget(j, id));
    match ipc::job_object_create(
        &mut c.objs,
        c.handles.table(),
        id,
        Rights::JOB,
        &mut ipc::Quota::new(c.mem.ledger(), payer),
    ) {
        Ok(h) => Ok((Some(h.0), None)),
        Err(x) => {
            c.mem.ledger().at(|j| j.release(id));
            Err(x)
        }
    }
}

/// The end of a process in job `job` (J8, T308; the kernel's `teardown_end`, after every other credit of its teardown), in this order, one take at a time:
/// the process count credited and the process's use of the job let go (the job's record lives on: its object holds a use while the process is counted
/// in `direct`); the NO_PROCESSES of the job's line brought up to date (`ipc::sync_job_signals`, the process still counted, so every object on the line
/// is alive); `terminated`, the caller's (the process object's TERMINATED); then the process's count in its job goes (JBO1), which may release the job
/// object's structure reference. The signal never rises before what the process was charged is back.
pub fn process_left_job(
    objs: &mut ipc::Kobjs,
    jobs: &mut dyn kcore::job::JobsAt,
    job: kcore::job::JobId,
    terminated: impl FnOnce(&mut ipc::Kobjs),
) {
    // (the record's use goes before the sync: the job's object holds another while the process is counted, so the walk reads a live record and head)
    debug_assert!(
        job == kcore::job::JobId::ROOT || jobs.heads().obj(job).is_some(),
        "a job with a process has its object"
    );
    jobs.at(|j| {
        j.credit(job, kcore::job::Resource::Processes, 1);
        j.release(job);
    });
    ipc::sync_job_signals(objs, jobs, job);
    terminated(objs);
    ipc::job_direct_down(objs, jobs.heads(), job);
}

/// A job object's destruction (JBO1, JBO2): the owner's cleanup of a buried `KObj::Job` (the kernel's `bury`, the host harnesses'). The object's steps
/// (`ipc::job_object_gone`: its exception channel end out of the dead body with the head's bit, the head's name, its use of the record, its parent's
/// count), then that end closed on the kernel's table (`close_bounded`: what a channel with queued messages leaves owed is paid by the cleanup's
/// caller, KW1; the kernel asks the collector for it). So a job's channel never outlives its object, which lives while a handle, a process of the job or
/// a live child job object holds it.
/// Allocates nothing (KT9).
pub fn job_object_destroyed(
    us: &mut impl crate::AsProcCx,
    jobs: &mut dyn kcore::job::JobsAt,
    j: &ipc::JobObj,
) {
    let us = us.proc_cx();
    if let Some(end) = ipc::job_object_gone(
        &mut kcore::ipc::Kobjs::new(&us.shared.reg, &mut *us.sec),
        jobs,
        j,
    ) {
        let _ = us.shared.ktable.lock().close_bounded(
            &mut kcore::ipc::Kobjs::new(&us.shared.reg, &mut *us.sec),
            end,
        );
    }
}

/// `job_set_nonpaged(swap, job)` (T323, OD253): set the job's NONPAGED flag. `swap` must be a swap resource handle with MANAGE (BAD_HANDLE, WRONG_TYPE,
/// ACCESS_DENIED: the root resource is not one), `job` a job handle with SET_LIMITS. The flag is the job's own and is never cleared; a job is NONPAGED
/// while it or any ancestor has it set. The handles are checked in that order, and nothing changes on an error; setting it again changes nothing.
#[inline(never)]
fn job_set_nonpaged(a: &[u64; 6], c: &mut JobCtx<'_>) -> Result<(), Status> {
    ipc::swap_of(&c.o.objs, &c.o.handles, Handle(a[0]))?;
    let job = ipc::job_of(&c.o.objs, &c.o.handles, Handle(a[1]), JobRights::SET_LIMITS)?;
    c.jobs.at(|j| j.set_nonpaged(job)).map_err(job_status)
}

/// `job_set_limits(job, limits, size)`: the limits record of `size` bytes at `limits` (`read_limits`) replaces every limit the job has of its own, the region
/// limit and the two I/O limits with the rest; the handle is checked before the record is read (BAD_HANDLE before a bad pointer). Usage above a new limit
/// is not undone (later charges fail until it is back under).
#[inline(never)]
fn job_set_limits<M: PhysMem>(a: &[u64; 6], c: &mut Ctx<'_, M>) -> Result<(), Status> {
    let job = ipc::job_of(&c.objs, &c.handles, Handle(a[0]), JobRights::SET_LIMITS)?;
    let limits = read_limits(c, a[1], a[2])?;
    c.mem
        .ledger()
        .at(|j| j.set_limits(job, limits))
        .map_err(job_status)
}
