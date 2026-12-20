//! DL3 (OD423): the code-creation policy of a job (`abi::deny::MAKE_EXEC`), at the calls that make a VMO. A job that may not make executable memory still makes VMOs; their
//! handles lack EXECUTE. The calls over a process table (`vmo_create_child`, `process_map`, `process_protect`, `vmo_seal`) are `proc_calls.rs`'s.
use abi::rights::{Rights, VmoRights};
use abi::syscall as nr;
use kcore::job::{JobId, Limits};

mod common;
use common::world;

fn has_execute(w: &mut common::World, h: u64) -> bool {
    Rights(w.basic_record(h).unwrap().rights as u32).has(VmoRights::EXECUTE)
}

#[test]
fn the_policy_is_a_deny_bit_that_only_grows_and_every_job_below_inherits() {
    let w = world();
    let sub = w
        .jobs
        .create(
            JobId::ROOT,
            Limits {
                deny: abi::deny::MAKE_EXEC,
                ..Limits::UNLIMITED
            },
        )
        .unwrap();
    let below = w.jobs.create(sub, Limits::UNLIMITED).unwrap();
    let other = w.jobs.create(JobId::ROOT, Limits::UNLIMITED).unwrap();
    assert!(!w.jobs.may_make_exec(sub));
    assert!(!w.jobs.may_make_exec(below), "a job below inherits it");
    assert!(w.jobs.may_make_exec(other), "a job beside it does not");
    assert!(w.jobs.may_make_exec(JobId::ROOT), "it is off by default");
    // it can never be cleared, by the job or below it
    assert_eq!(
        w.jobs.set_limits(sub, Limits::UNLIMITED),
        Err(kcore::job::JobError::Widened)
    );
    assert!(!w.jobs.may_make_exec(sub));
    // the bit is no argument of `admit`: a job that may not make code is still admitted for every creating call
    assert!(w.jobs.admit(sub, abi::deny::VMO).is_ok());
    // a bit the kernel does not know is still refused, and this one is known
    assert_eq!(
        abi::deny::KNOWN & abi::deny::MAKE_EXEC,
        abi::deny::MAKE_EXEC
    );
}

#[test]
fn a_vmo_a_job_under_the_policy_makes_has_no_execute_and_is_otherwise_the_same() {
    let mut w = world();
    let policed = w
        .jobs
        .create(
            JobId::ROOT,
            Limits {
                deny: abi::deny::MAKE_EXEC,
                ..Limits::UNLIMITED
            },
        )
        .unwrap();
    // by default, in the root job: EXECUTE (the policy is on)
    let (v, _) = w.ok(nr::VMO_CREATE, [8192, 0, 0, 0, 0, 0]);
    assert!(has_execute(&mut w, v.unwrap()));
    // under the bit: made, not refused, and without EXECUTE
    w.job = policed;
    for (what, a) in [
        ("plain", [8192, 0, 0, 0, 0, 0]),
        ("resizable", [8192, 0, abi::vmo_flags::RESIZABLE, 0, 0, 0]),
        ("reserve", [8192, 0, abi::vmo_flags::RESERVE, 0, 0, 0]),
    ] {
        let (h, _) = w.ok(nr::VMO_CREATE, a);
        let h = h.unwrap();
        let rights = Rights(w.basic_record(h).unwrap().rights as u32);
        assert!(!rights.has(VmoRights::EXECUTE), "{what}");
        for r in [
            Rights::READ,
            Rights::WRITE,
            Rights::DUPLICATE,
            Rights::TRANSFER,
        ] {
            assert!(rights.contains(r), "{what}: the other rights are as before");
        }
        assert!(rights.has(VmoRights::MAP), "{what}");
    }
    // the job a creating call names is the one whose policy counts: a caller under the bit charging an object to the root job makes executable memory, as the
    // VMO is the root job's
    let rj = common::job_handle_in(
        &mut w.objs.cx(),
        &mut w.handles,
        &mut w.jobs,
        JobId::ROOT,
        Rights::JOB,
    );
    let (h, _) = w.ok(nr::VMO_CREATE, [8192, rj, 0, 0, 0, 0]);
    assert!(
        has_execute(&mut w, h.unwrap()),
        "the policy is the payer's, not the caller's"
    );
    // a job below the bit, named from outside it, is under it
    let below = w.jobs.create(policed, Limits::UNLIMITED).unwrap();
    w.job = JobId::ROOT;
    let bj = common::job_handle_in(
        &mut w.objs.cx(),
        &mut w.handles,
        &mut w.jobs,
        below,
        Rights::JOB,
    );
    let (h, _) = w.ok(nr::VMO_CREATE, [8192, bj, 0, 0, 0, 0]);
    assert!(!has_execute(&mut w, h.unwrap()));
}

#[test]
fn a_large_vmo_of_a_job_under_the_policy_has_no_execute_either() {
    let mut w = common::world_with_frames(64, 2000);
    let policed = w
        .jobs
        .create(
            JobId::ROOT,
            Limits {
                deny: abi::deny::MAKE_EXEC,
                ..Limits::UNLIMITED
            },
        )
        .unwrap();
    let a = [
        abi::vmo_flags::LARGE_BLOCK_BYTES,
        0,
        abi::vmo_flags::LARGE,
        0,
        0,
        0,
    ];
    w.job = JobId::ROOT;
    let (h, _) = w.ok(nr::VMO_CREATE, a);
    assert!(has_execute(&mut w, h.unwrap()), "off by default");
    w.job = policed;
    let (h, _) = w.ok(nr::VMO_CREATE, a);
    assert!(!has_execute(&mut w, h.unwrap()));
}
