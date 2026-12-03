//! T323 (OD253): the NONPAGED flag of a job, on the host: `job_set_nonpaged(swap, job)` needs the swap resource (a child of the root resource, `resource_swap`)
//! and a job handle with SET_LIMITS, the flag is the job's own and never cleared, and a job is NONPAGED while it or any ancestor has it set (so a child made
//! before or after is covered); `job_info` 15 reads it. The error rows of SYSCALLS.md; nothing changes on an error. No loop here waits on anything.
use abi::rights::Rights;
use abi::status::Status;
use abi::syscall as nr;
use kcore::ipc::{self, Quota};
use kcore::job::JobId;

mod common;
use common::*;

/// A handle to the root job with `rights`.
fn root_job(w: &mut World, rights: Rights) -> u64 {
    let mut q = Quota {
        jobs: &mut w.jobs,
        job: Some(JobId::ROOT),
    };
    ipc::job_object_create(&mut w.objs, &mut w.handles, JobId::ROOT, rights, &mut q)
        .unwrap()
        .0
}

/// The swap resource, as `resource_swap` makes it (the kernel call is `proc_call`'s, tested in `proc_calls.rs`).
fn swap(w: &mut World) -> u64 {
    let mut q = Quota {
        jobs: &mut w.jobs,
        job: Some(JobId::ROOT),
    };
    ipc::swap_object_create_in(&mut w.objs, &mut w.handles, &mut q)
        .unwrap()
        .0
}

/// A child of `parent` with no limits of its own.
fn child(w: &mut World, parent: u64) -> u64 {
    let rec: Vec<u8> = [u64::MAX; abi::job_limits::V1_WORDS]
        .iter()
        .flat_map(|v| v.to_le_bytes())
        .collect();
    w.poke(BASE, &rec);
    w.ok(
        nr::JOB_CREATE,
        [parent, BASE, abi::job_limits::MIN_BYTES as u64, 0, 0, 0],
    )
    .0
    .unwrap()
}

/// `job_info(job, 15)`: (NONPAGED now, the job's own flag).
fn flag(w: &mut World, job: u64) -> (u64, u64) {
    let (used, own) = w.ok(nr::JOB_INFO, [job, 15, 0, 0, 0, 0]);
    (used.unwrap(), own.unwrap())
}

#[test]
fn job_set_nonpaged_needs_the_swap_resource_and_a_job() {
    let mut w = world();
    let root = root_job(&mut w, Rights::JOB);
    let j = child(&mut w, root);
    let sw = swap(&mut w);
    // the swap resource argument: no handle, a handle of another kind (the root resource is not the swap resource), one without MANAGE
    assert_eq!(
        w.err(nr::JOB_SET_NONPAGED, [0x999, j, 0, 0, 0, 0]),
        Status::BadHandle
    );
    assert_eq!(
        w.err(nr::JOB_SET_NONPAGED, [j, j, 0, 0, 0, 0]),
        Status::WrongType,
        "a job is not a resource"
    );
    let res = {
        let mut q = Quota {
            jobs: &mut w.jobs,
            job: Some(JobId::ROOT),
        };
        ipc::resource_object_create_in(&mut w.objs, &mut w.handles, &mut q)
            .unwrap()
            .0
    };
    assert_eq!(
        w.err(nr::JOB_SET_NONPAGED, [res, j, 0, 0, 0, 0]),
        Status::WrongType,
        "the root resource is not the swap resource: the grant is its own and narrower"
    );
    let weak = w.narrow(sw, Rights::DUPLICATE);
    assert_eq!(
        w.err(nr::JOB_SET_NONPAGED, [weak, j, 0, 0, 0, 0]),
        Status::AccessDenied
    );
    // the job argument
    assert_eq!(
        w.err(nr::JOB_SET_NONPAGED, [sw, 0x999, 0, 0, 0, 0]),
        Status::BadHandle
    );
    assert_eq!(
        w.err(nr::JOB_SET_NONPAGED, [sw, sw, 0, 0, 0, 0]),
        Status::WrongType
    );
    let inspect_only = w.narrow(j, Rights::INSPECT);
    assert_eq!(
        w.err(nr::JOB_SET_NONPAGED, [sw, inspect_only, 0, 0, 0, 0]),
        Status::AccessDenied,
        "SET_LIMITS is the right to change what a job may hold, and this is one"
    );
    assert_eq!(flag(&mut w, j), (0, 0), "no refusal changed anything");
    // and the real call, which is for good: a second one changes nothing
    w.ok(nr::JOB_SET_NONPAGED, [sw, j, 0, 0, 0, 0]);
    assert_eq!(flag(&mut w, j), (1, 1));
    w.ok(nr::JOB_SET_NONPAGED, [sw, j, 0, 0, 0, 0]);
    assert_eq!(flag(&mut w, j), (1, 1));
}

#[test]
fn the_flag_is_the_jobs_own_and_children_made_before_or_after_are_covered() {
    let mut w = world();
    let root = root_job(&mut w, Rights::JOB);
    let sw = swap(&mut w);
    let parent = child(&mut w, root);
    let early = child(&mut w, parent);
    w.ok(nr::JOB_SET_NONPAGED, [sw, parent, 0, 0, 0, 0]);
    let late = child(&mut w, parent);
    let grand = child(&mut w, late);
    // the parent has the flag; a child made before it, a child made after and a grandchild are NONPAGED by it, and none has it of its own
    assert_eq!(flag(&mut w, parent), (1, 1));
    for j in [early, late, grand] {
        assert_eq!(flag(&mut w, j), (1, 0));
    }
    assert_eq!(flag(&mut w, root), (0, 0), "the flag does not go up");
    // a flag of the child's own changes what it reads as its own, not that it was covered already
    w.ok(nr::JOB_SET_NONPAGED, [sw, early, 0, 0, 0, 0]);
    assert_eq!(flag(&mut w, early), (1, 1));
    // a job made under it is covered
    let under = child(&mut w, early);
    assert_eq!(flag(&mut w, under), (1, 0));
}

#[test]
fn a_handle_the_caller_does_not_hold_is_no_authority() {
    // (the swap resource is a capability, not a name: a closed handle is BAD_HANDLE)
    let mut w = world();
    let root = root_job(&mut w, Rights::JOB);
    let j = child(&mut w, root);
    let sw = swap(&mut w);
    w.ok(nr::HANDLE_CLOSE, [sw, 0, 0, 0, 0, 0]);
    assert_eq!(
        w.err(nr::JOB_SET_NONPAGED, [sw, j, 0, 0, 0, 0]),
        Status::BadHandle
    );
    assert_eq!(flag(&mut w, j), (0, 0));
}
