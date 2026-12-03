//! The job calls on the host (TS3b): `job_create`, `job_set_limits`, `job_info`, with the error rows of SYSCALLS.md.
use abi::rights::Rights;
use abi::status::Status;
use abi::syscall as nr;
use kcore::ipc::{self, Quota};
use kcore::job::{JobId, Limits, UNLIMITED};
use ksys::wide_argument_error;

mod common;
use common::*;

/// A handle to the root job with `rights`.
fn root_handle(w: &mut World, rights: Rights) -> u64 {
    let mut q = Quota {
        jobs: &mut w.jobs,
        job: Some(JobId::ROOT),
    };

    ipc::job_object_create(&mut w.objs, &mut w.handles, JobId::ROOT, rights, &mut q)
        .unwrap()
        .0
}

/// The eight-word record (`abi::job_limits::V1_WORDS`, the first version) with the six counted limits, the kernel-bytes limit derived (0) and no limit on large pages.
fn limits(l: [u64; 6]) -> Vec<u8> {
    limits7([l[0], l[1], l[2], l[3], l[4], l[5], 0])
}

fn limits7(l: [u64; abi::job_limits::V1_WORDS - 1]) -> Vec<u8> {
    l.iter()
        .chain(&[u64::MAX])
        .flat_map(|v| v.to_le_bytes())
        .collect()
}

/// The whole record (`abi::job_limits::BYTES`): no limits on the first six, the kernel-bytes limit derived, no limit on large pages, `set` and the three
/// fields it governs (AC3), and no creation policy (AC4).
fn limits_full(set: u64, regions: u64, io_pages: u64, io_vectors: u64) -> Vec<u8> {
    limits_policy(set, regions, io_pages, io_vectors, 0)
}

/// `limits_full` with the creation-policy mask `deny` (word 12, AC4).
fn limits_policy(set: u64, regions: u64, io_pages: u64, io_vectors: u64, deny: u64) -> Vec<u8> {
    [
        NONE, NONE, NONE, NONE, NONE, NONE, 0, NONE, set, regions, io_pages, io_vectors, deny,
    ]
    .iter()
    .flat_map(|v| v.to_le_bytes())
    .collect()
}

const FULL: u64 = abi::job_limits::BYTES as u64;

const NONE: u64 = UNLIMITED;

#[test]
fn job_create_makes_a_child_with_the_limits() {
    let mut w = world();
    let root = root_handle(&mut w, Rights::JOB);
    w.poke(BASE, &limits([4, 8, 100, 3, 50, 4096]));
    let child = w.ok(nr::JOB_CREATE, [root, BASE, 64, 0, 0, 0]).0.unwrap();
    // the limits read back, and a fresh job uses nothing
    for (which, limit) in [(0, 4), (1, 8), (2, 100), (3, 3), (4, 50), (5, 4096)] {
        let (used, lim) = w.ok(nr::JOB_INFO, [child, which, 0, 0, 0, 0]);
        assert_eq!(lim, Some(limit), "limit {which}");
        assert!(used.is_some());
    }
    assert_eq!(
        w.ok(nr::JOB_INFO, [child, 7, 0, 0, 0, 0]),
        (Some(4), Some(4)),
        "the processors online, in both registers"
    );
    assert!(
        w.ok(nr::JOB_INFO, [child, 6, 0, 0, 0, 0]).0.is_some(),
        "the scheduling limits"
    );
}

#[test]
fn job_create_rows() {
    let mut w = world();
    let root = root_handle(&mut w, Rights::JOB);
    w.poke(BASE, &limits([NONE; 6]));
    assert_eq!(
        w.err(nr::JOB_CREATE, [0x999, BASE, 64, 0, 0, 0]),
        Status::BadHandle
    );
    let (ch, _) = w.pair(nr::CHANNEL_CREATE);
    assert_eq!(
        w.err(nr::JOB_CREATE, [ch, BASE, 64, 0, 0, 0]),
        Status::WrongType
    );
    let inspect_only = w.narrow(root, Rights::INSPECT);
    assert_eq!(
        w.err(nr::JOB_CREATE, [inspect_only, BASE, 64, 0, 0, 0]),
        Status::AccessDenied,
        "MANAGE is needed"
    );
    assert_eq!(
        w.err(nr::JOB_CREATE, [root, 0x10, 64, 0, 0, 0]),
        Status::InvalidArgs,
        "the limits cannot be read"
    );
    // a parent at its limit on jobs
    w.poke(BASE, &limits([NONE, NONE, NONE, 1, NONE, NONE]));
    let one = w.ok(nr::JOB_CREATE, [root, BASE, 64, 0, 0, 0]).0.unwrap();
    w.poke(BASE, &limits([NONE; 6]));
    w.ok(nr::JOB_CREATE, [one, BASE, 64, 0, 0, 0]);
    assert_eq!(
        w.err(nr::JOB_CREATE, [one, BASE, 64, 0, 0, 0]),
        Status::Quota,
        "the job allows one child job"
    );
    // and a child can never have more than its ancestor allows, whatever its own limits say
    let (used, _) = w.ok(nr::JOB_INFO, [one, 3, 0, 0, 0, 0]);
    assert_eq!(used, Some(1));
}

#[test]
fn job_create_failure_leaks_no_job() {
    let mut w = world();
    let tiny = w
        .jobs
        .create(
            JobId::ROOT,
            Limits {
                objects: 0,
                ..Limits::UNLIMITED
            },
        )
        .unwrap();
    // the parent's job may hold no object at all (AC4: the new job's handle is charged to the parent, the job the call names): the new job's object cannot be charged
    w.jobs.retain(tiny);
    let parent = ipc::job_object_create(
        &mut w.objs,
        &mut w.handles,
        tiny,
        Rights::JOB,
        &mut Quota {
            jobs: &mut w.jobs,
            job: Some(JobId::ROOT),
        },
    )
    .unwrap()
    .0;
    w.poke(BASE, &limits([NONE; 6]));
    let live = w.jobs.live();
    assert_eq!(
        w.err(nr::JOB_CREATE, [parent, BASE, 64, 0, 0, 0]),
        Status::Quota
    );
    assert_eq!(
        w.jobs.live(),
        live,
        "the job made for the refused call is released again"
    );
}

#[test]
fn job_set_limits_needs_set_limits_and_checks_rights_before_the_pointer() {
    let mut w = world();
    let root = root_handle(&mut w, Rights::JOB);
    w.poke(BASE, &limits([NONE; 6]));
    let child = w.ok(nr::JOB_CREATE, [root, BASE, 64, 0, 0, 0]).0.unwrap();
    assert_eq!(
        w.err(nr::JOB_SET_LIMITS, [0x999, BASE, 64, 0, 0, 0]),
        Status::BadHandle
    );
    let (ch, _) = w.pair(nr::CHANNEL_CREATE);
    assert_eq!(
        w.err(nr::JOB_SET_LIMITS, [ch, BASE, 64, 0, 0, 0]),
        Status::WrongType
    );
    let manage_only = w.narrow(child, Rights::MANAGE);
    assert_eq!(
        w.err(nr::JOB_SET_LIMITS, [manage_only, 0x10, 64, 0, 0, 0]),
        Status::AccessDenied,
        "rights first, the bad pointer is not touched"
    );
    assert_eq!(
        w.err(nr::JOB_SET_LIMITS, [child, 0x10, 64, 0, 0, 0]),
        Status::InvalidArgs
    );
    w.poke(BASE, &limits([7, NONE, NONE, NONE, NONE, NONE]));
    w.ok(nr::JOB_SET_LIMITS, [child, BASE, 64, 0, 0, 0]);
    assert_eq!(w.ok(nr::JOB_INFO, [child, 0, 0, 0, 0, 0]).1, Some(7));
}

/// T254 (OD213 (8)): the seventh word is the job's kernel-bytes limit; 0 is the derived default (the page limit times 512, no limit with no
/// page limit), which `job_info` 8 reports as the limit in force; `job_set_limits` sets it and sets it back.
#[test]
fn the_kernel_bytes_limit_is_the_seventh_word_and_zero_derives_it() {
    let mut w = world();
    let root = root_handle(&mut w, Rights::JOB);
    w.poke(BASE, &limits([NONE, NONE, 100, NONE, NONE, NONE]));
    let child = w.ok(nr::JOB_CREATE, [root, BASE, 64, 0, 0, 0]).0.unwrap();
    assert_eq!(
        w.ok(nr::JOB_INFO, [child, 8, 0, 0, 0, 0]).1,
        Some(100 * 512),
        "derived: the page limit times 512"
    );
    w.poke(BASE, &limits7([NONE, NONE, 100, NONE, NONE, NONE, 123_456]));
    w.ok(nr::JOB_SET_LIMITS, [child, BASE, 64, 0, 0, 0]);
    assert_eq!(
        w.ok(nr::JOB_INFO, [child, 8, 0, 0, 0, 0]).1,
        Some(123_456),
        "its own, whatever the page limit"
    );
    assert_eq!(w.ok(nr::JOB_INFO, [child, 2, 0, 0, 0, 0]).1, Some(100));
    w.poke(BASE, &limits([NONE; 6]));
    w.ok(nr::JOB_SET_LIMITS, [child, BASE, 64, 0, 0, 0]);
    assert_eq!(
        w.ok(nr::JOB_INFO, [child, 8, 0, 0, 0, 0]).1,
        Some(NONE),
        "derived from no page limit: no limit"
    );
    // a child made with a limit of its own
    w.poke(BASE, &limits7([NONE, NONE, 1, NONE, NONE, NONE, 1 << 20]));
    let own = w.ok(nr::JOB_CREATE, [root, BASE, 64, 0, 0, 0]).0.unwrap();
    assert_eq!(w.ok(nr::JOB_INFO, [own, 8, 0, 0, 0, 0]).1, Some(1 << 20));
}

#[test]
fn job_info_rows() {
    let mut w = world();
    let root = root_handle(&mut w, Rights::JOB);
    assert_eq!(
        w.err(nr::JOB_INFO, [0x999, 0, 0, 0, 0, 0]),
        Status::BadHandle
    );
    let (ch, _) = w.pair(nr::CHANNEL_CREATE);
    assert_eq!(w.err(nr::JOB_INFO, [ch, 0, 0, 0, 0, 0]), Status::WrongType);
    let manage_only = w.narrow(root, Rights::MANAGE);
    assert_eq!(
        w.err(nr::JOB_INFO, [manage_only, 0, 0, 0, 0, 0]),
        Status::AccessDenied
    );
    assert_eq!(
        w.err(nr::JOB_INFO, [root, 16, 0, 0, 0, 0]),
        Status::InvalidArgs
    );
    // the usage counts what was made: a channel is two objects, charged to the job
    let before = w.ok(nr::JOB_INFO, [root, 4, 0, 0, 0, 0]).0.unwrap();
    w.pair(nr::CHANNEL_CREATE);
    assert_eq!(
        w.ok(nr::JOB_INFO, [root, 4, 0, 0, 0, 0]).0.unwrap(),
        before + 2
    );
}

#[test]
fn a_job_handle_is_a_full_register_and_a_value_that_names_nothing_is_bad_handle() {
    let mut w = world();
    for n in [nr::JOB_CREATE, nr::JOB_SET_LIMITS, nr::JOB_INFO] {
        // (AB1: no width rule on a handle; the table refuses what it does not hold)
        assert_eq!(wide_argument_error(n, &[1 << 32, 0, 0, 0, 0, 0]), None);
        assert_eq!(w.err(n, [1 << 40 | 1, 0, 0, 0, 0, 0]), Status::BadHandle);
    }
}

/// SCHED-SMP-SPEC 4.5, 4.10: `job_info` 9 is the RT time run in the current window against the budget, 10 the CPU time of the job and
/// the jobs below it; a reused slot starts from nothing.
#[test]
fn job_info_reports_rt_and_cpu_time_of_the_subtree() {
    let mut w = world();
    let root = root_handle(&mut w, Rights::JOB);
    w.poke(BASE, &limits([NONE; 6]));
    let a = w.ok(nr::JOB_CREATE, [root, BASE, 64, 0, 0, 0]).0.unwrap();
    let b = w.ok(nr::JOB_CREATE, [a, BASE, 64, 0, 0, 0]).0.unwrap();
    let ids = w.jobs.live_ids();
    let (ja, jb) = (ids[1].index(), ids[2].index());
    assert_eq!(
        w.ok(nr::JOB_INFO, [a, 9, 0, 0, 0, 0]),
        (Some(0), Some(100_000_000))
    );
    let (ta, tb) = (w.job_sched.tag(ja), w.job_sched.tag(jb));
    w.job_sched.charge(ta, 30_000_000, true, 40_000_000); // 30 ms of RT time in window 0
    w.job_sched.charge(tb, 5_000_000, false, 45_000_000); // 5 ms of ordinary time in the child
    assert_eq!(w.ok(nr::JOB_INFO, [a, 9, 0, 0, 0, 0]).0, Some(30_000_000));
    assert_eq!(
        w.ok(nr::JOB_INFO, [a, 10, 0, 0, 0, 0]),
        (Some(35_000_000), Some(0)),
        "the job and the child"
    );
    assert_eq!(
        w.ok(nr::JOB_INFO, [b, 10, 0, 0, 0, 0]).0,
        Some(5_000_000),
        "the child alone"
    );
    assert_eq!(
        w.ok(nr::JOB_INFO, [b, 9, 0, 0, 0, 0]).0,
        Some(0),
        "the child ran no RT time"
    );
}

#[test]
fn a_job_slot_that_is_used_again_starts_with_no_cpu_time() {
    let mut w = world();
    let root = root_handle(&mut w, Rights::JOB);
    w.poke(BASE, &limits([NONE; 6]));
    w.ok(nr::JOB_CREATE, [root, BASE, 64, 0, 0, 0]);
    // (the next job takes slot 2: time left there by an earlier job must not show in it)
    w.job_sched.charge(2, 9_000_000, true, 9_000_000);
    let b = w.ok(nr::JOB_CREATE, [root, BASE, 64, 0, 0, 0]).0.unwrap();
    assert_eq!(w.jobs.live_ids()[2].index(), 2);
    assert_eq!(w.ok(nr::JOB_INFO, [b, 10, 0, 0, 0, 0]).0, Some(0));
    assert_eq!(w.ok(nr::JOB_INFO, [b, 9, 0, 0, 0, 0]).0, Some(0));
}

/// PL8 (AC3: a field of the limits record): the region limit needs SET_LIMITS (as `job_set_limits` does), shows in `job_info` 11 as the effective limit (the
/// smallest along the ancestors, at most `MAX_REGIONS`), and a child inherits what its parent set. A record that does not set it clears it.
#[test]
fn the_region_limit_is_a_quota_that_children_inherit() {
    use abi::job_limits::REGIONS;
    let mut w = world();
    let root = root_handle(&mut w, Rights::JOB);
    w.poke(BASE, &limits([NONE; 6]));
    let parent = w.ok(nr::JOB_CREATE, [root, BASE, 64, 0, 0, 0]).0.unwrap();
    let max = abi::limits::MAX_REGIONS as u64;
    assert_eq!(
        w.ok(nr::JOB_INFO, [parent, 11, 0, 0, 0, 0]),
        (Some(max), Some(max)),
        "no quota: the backstop"
    );
    w.poke(BASE, &limits_full(REGIONS, 100, 0, 0));
    w.ok(nr::JOB_SET_LIMITS, [parent, BASE, FULL, 0, 0, 0]);
    w.poke(BASE, &limits([NONE; 6]));
    let child = w.ok(nr::JOB_CREATE, [parent, BASE, 64, 0, 0, 0]).0.unwrap();
    assert_eq!(
        w.ok(nr::JOB_INFO, [child, 11, 0, 0, 0, 0]).0,
        Some(100),
        "a child inherits"
    );
    // a child's own limit may be lower, never higher than the parent's
    w.poke(BASE, &limits_full(REGIONS, 10, 0, 0));
    w.ok(nr::JOB_SET_LIMITS, [child, BASE, FULL, 0, 0, 0]);
    assert_eq!(w.ok(nr::JOB_INFO, [child, 11, 0, 0, 0, 0]).0, Some(10));
    w.poke(BASE, &limits_full(REGIONS, 1 << 40, 0, 0));
    w.ok(nr::JOB_SET_LIMITS, [child, BASE, FULL, 0, 0, 0]);
    assert_eq!(w.ok(nr::JOB_INFO, [child, 11, 0, 0, 0, 0]).0, Some(100));
    // a limit of zero is a limit: no region at all (the mask, not the value, says it is set)
    w.poke(BASE, &limits_full(REGIONS, 0, 0, 0));
    w.ok(nr::JOB_SET_LIMITS, [child, BASE, FULL, 0, 0, 0]);
    assert_eq!(w.ok(nr::JOB_INFO, [child, 11, 0, 0, 0, 0]).0, Some(0));
    // the value of a field the mask does not set is ignored; a first-version record sets none, so it clears the limit
    w.poke(BASE, &limits_full(0, 5, 6, 7));
    w.ok(nr::JOB_SET_LIMITS, [child, BASE, FULL, 0, 0, 0]);
    assert_eq!(w.ok(nr::JOB_INFO, [child, 11, 0, 0, 0, 0]).0, Some(100));
    assert_eq!(w.ok(nr::JOB_INFO, [child, 12, 0, 0, 0, 0]).1, Some(NONE));
    w.poke(BASE, &limits_full(REGIONS, 3, 0, 0));
    w.ok(nr::JOB_SET_LIMITS, [child, BASE, FULL, 0, 0, 0]);
    w.poke(BASE, &limits([NONE; 6]));
    w.ok(nr::JOB_SET_LIMITS, [child, BASE, 64, 0, 0, 0]);
    assert_eq!(
        w.ok(nr::JOB_INFO, [child, 11, 0, 0, 0, 0]).0,
        Some(100),
        "a record of the first version clears it"
    );
    // a job made with the limit has it
    w.poke(BASE, &limits_full(REGIONS, 9, 0, 0));
    let own = w
        .ok(nr::JOB_CREATE, [parent, BASE, FULL, 0, 0, 0])
        .0
        .unwrap();
    assert_eq!(w.ok(nr::JOB_INFO, [own, 11, 0, 0, 0, 0]).0, Some(9));
    // the rights come first
    let weak = w.narrow(child, Rights::MANAGE);
    assert_eq!(
        w.err(nr::JOB_SET_LIMITS, [weak, BASE, FULL, 0, 0, 0]),
        Status::AccessDenied
    );
}

/// T318: the eighth word is the job's limit on large pages (`u64::MAX` none of its own, 0 none allowed), and `job_info` 14 reports the pages of LARGE VMOs
/// held in the job and below it and the limit.
#[test]
fn the_large_pages_limit_is_the_eighth_word() {
    let mut w = world();
    let root = root_handle(&mut w, Rights::JOB);
    let words = |large: u64| -> Vec<u8> {
        [NONE, NONE, NONE, NONE, NONE, NONE, 0, large]
            .iter()
            .flat_map(|v| v.to_le_bytes())
            .collect()
    };
    w.poke(BASE, &words(1024));
    let child = w.ok(nr::JOB_CREATE, [root, BASE, 64, 0, 0, 0]).0.unwrap();
    assert_eq!(
        w.ok(nr::JOB_INFO, [child, 14, 0, 0, 0, 0]),
        (Some(0), Some(1024))
    );
    // none of its own: u64::MAX
    w.poke(BASE, &words(NONE));
    w.ok(nr::JOB_SET_LIMITS, [child, BASE, 64, 0, 0, 0]);
    assert_eq!(w.ok(nr::JOB_INFO, [child, 14, 0, 0, 0, 0]).1, Some(NONE));
    // none allowed: 0
    w.poke(BASE, &words(0));
    w.ok(nr::JOB_SET_LIMITS, [child, BASE, 64, 0, 0, 0]);
    assert_eq!(w.ok(nr::JOB_INFO, [child, 14, 0, 0, 0, 0]).1, Some(0));
}

/// AC3 (SYSCALLS.md "Versioned records"): the limits record of `job_create` and `job_set_limits` is a `(ptr, size)` record. A size below the first version
/// (64) or above 4096 is INVALID_ARGS, a shorter record than the kernel knows (96) is zero-extended (it sets no region or I/O limit), a longer one is
/// accepted only with a zero tail (NOT_SUPPORTED otherwise), a bad pointer is INVALID_ARGS, a set bit the kernel does not know is INVALID_ARGS, and every
/// refusal changes nothing.
#[test]
fn the_limits_record_is_a_versioned_ptr_size_record() {
    use abi::job_limits::{BYTES, MIN_BYTES, REGIONS};
    let mut w = world();
    let root = root_handle(&mut w, Rights::JOB);
    let max = abi::limits::MAX_REGIONS as u64;
    // a record that sets the region limit (77), `size` bytes of it (zero-padded past the known record)
    let rec = |size: usize| -> Vec<u8> {
        let mut v = limits_full(REGIONS, 77, 0, 0);
        v.resize(size.max(BYTES), 0);
        v.truncate(size);
        v
    };
    w.poke(BASE, &limits([NONE; 6]));
    let target = w.ok(nr::JOB_CREATE, [root, BASE, 64, 0, 0, 0]).0.unwrap();
    let region_of = |w: &mut World, job: u64| w.ok(nr::JOB_INFO, [job, 11, 0, 0, 0, 0]).0.unwrap();
    for n in [nr::JOB_CREATE, nr::JOB_SET_LIMITS] {
        let handle = if n == nr::JOB_CREATE { root } else { target };
        // the call, and the job it made or set, or its status
        let call = |w: &mut World, at: u64, size: u64| -> Result<u64, Status> {
            match w.call(n, [handle, at, size, 0, 0, 0]).expect("handled") {
                Ok((h, _)) => Ok(if n == nr::JOB_CREATE {
                    h.unwrap()
                } else {
                    target
                }),
                Err(e) => Err(e.0),
            }
        };
        // the job's limit is cleared again before each success of SET_LIMITS, so that what a call set is what it shows
        let reset = |w: &mut World| {
            w.poke(BASE, &limits([NONE; 6]));
            w.ok(nr::JOB_SET_LIMITS, [target, BASE, 64, 0, 0, 0]);
        };
        reset(&mut w);
        // the first version, and between versions: zero-extended. At 64 bytes the mask is missing, so no field is set; at 72 the mask is there and
        // sets the region limit, whose word is missing, so it reads zero (a limit of no regions); from 80 the word is the caller's
        for (size, want) in [(64, max), (72, 0), (80, 77), (88, 77)] {
            reset(&mut w);
            w.poke(BASE, &rec(BYTES));
            let j = call(&mut w, BASE, size).unwrap();
            assert_eq!(
                region_of(&mut w, j),
                want,
                "{n} size {size}: a field the record does not reach reads as zero"
            );
        }
        // exactly the known size, and longer with a zero tail
        for size in [BYTES, BYTES + 8, 200, 4096] {
            reset(&mut w);
            w.poke(BASE, &rec(size));
            let j = call(&mut w, BASE, size as u64).unwrap();
            assert_eq!(region_of(&mut w, j), 77, "{n} size {size}");
        }
        // the refusals, with the target at 77 (set_limits) or whatever it is (create): none changes anything
        let (live, target_region) = (w.jobs.live(), region_of(&mut w, target));
        w.poke(BASE, &rec(BYTES));
        // below the first version and above the largest record: refused before the pointer is read
        for size in [0, 1, 8, MIN_BYTES as u64 - 1, 4097, 1 << 20, u64::MAX] {
            assert_eq!(
                call(&mut w, BASE, size),
                Err(Status::InvalidArgs),
                "{n} size {size}"
            );
            assert_eq!(
                call(&mut w, 0, size),
                Err(Status::InvalidArgs),
                "{n} size {size}, no pointer"
            );
        }
        // a non-zero byte at each end of the tail past the known record, and in the middle
        for (size, at) in [
            (BYTES + 1, BYTES),
            (BYTES + 8, BYTES + 7),
            (200, 199),
            (200, BYTES),
            (4096, 4095),
            (4096, 1000),
        ] {
            let mut r = rec(size);
            r[at] = 1;
            w.poke(BASE, &r);
            assert_eq!(
                call(&mut w, BASE, size as u64),
                Err(Status::NotSupported),
                "{n} size {size}, byte {at}"
            );
        }
        // a bit of `set` the kernel does not know
        let mut r = rec(BYTES);
        r[64..72].copy_from_slice(&(REGIONS | 8).to_le_bytes());
        w.poke(BASE, &r);
        assert_eq!(
            call(&mut w, BASE, BYTES as u64),
            Err(Status::InvalidArgs),
            "{n} an unknown set bit"
        );
        // a bad pointer, and records that run off the end of the mapping (the whole record is read, a zero tail too)
        w.poke(BASE, &rec(BYTES));
        for at in [0x10, 0, BASE + 16 * 4096 - 8] {
            assert_eq!(
                call(&mut w, at, BYTES as u64),
                Err(Status::InvalidArgs),
                "{n} pointer {at:#x}"
            );
        }
        assert_eq!(
            call(&mut w, BASE + 16 * 4096 - 64, 128),
            Err(Status::InvalidArgs),
            "{n} a zero tail past the end of the mapping"
        );
        assert_eq!(
            (w.jobs.live(), region_of(&mut w, target)),
            (live, target_region),
            "{n}: the refusals changed nothing"
        );
        // a page boundary inside the record
        reset(&mut w);
        let at = BASE + 4096 - 40;
        w.poke(at, &rec(BYTES));
        let j = call(&mut w, at, BYTES as u64).unwrap();
        assert_eq!(region_of(&mut w, j), 77, "{n} across a page boundary");
    }
}

/// AC4: the creation-policy mask is word 12 of the limits record. `job_create` sets it; `job_set_limits` may add bits and never clears one (ACCESS_DENIED, after the
/// handle's rights and the record's own errors, with nothing changed); a bit the kernel does not know is INVALID_ARGS; a record that stops short of the word reads
/// a zero mask, so it is refused on a job that has a bit of its own, and is accepted where the mask is empty.
#[test]
fn the_creation_policy_is_the_thirteenth_word_and_only_grows() {
    use abi::deny::{CHANNEL, EVENT, KNOWN, VMO};
    let mut w = world();
    let root = root_handle(&mut w, Rights::JOB);
    let mask_of = |w: &mut World, h: u64| -> u64 {
        let e = w.handles.get(abi::Handle(h)).unwrap();
        let ipc::KObj::Job(j) = w.objs.get(e.obj).unwrap() else {
            panic!("a job")
        };
        w.jobs.limits(j.id).unwrap().deny
    };
    // job_create sets it
    w.poke(BASE, &limits_policy(0, 0, 0, 0, CHANNEL | VMO));
    let job = w.ok(nr::JOB_CREATE, [root, BASE, FULL, 0, 0, 0]).0.unwrap();
    assert_eq!(mask_of(&mut w, job), CHANNEL | VMO);
    // a bit the kernel does not know: INVALID_ARGS, from either call, and nothing made or changed
    let unknown = !KNOWN & (1 << 40);
    w.poke(BASE, &limits_policy(0, 0, 0, 0, unknown));
    let live = w.jobs.live();
    assert_eq!(
        w.err(nr::JOB_CREATE, [root, BASE, FULL, 0, 0, 0]),
        Status::InvalidArgs
    );
    assert_eq!(
        w.err(nr::JOB_SET_LIMITS, [job, BASE, FULL, 0, 0, 0]),
        Status::InvalidArgs
    );
    assert_eq!(w.jobs.live(), live);
    assert_eq!(mask_of(&mut w, job), CHANNEL | VMO);
    // adding a bit, and setting the same mask again, are allowed
    w.poke(BASE, &limits_policy(0, 0, 0, 0, CHANNEL | VMO | EVENT));
    w.ok(nr::JOB_SET_LIMITS, [job, BASE, FULL, 0, 0, 0]);
    assert_eq!(mask_of(&mut w, job), CHANNEL | VMO | EVENT);
    w.ok(nr::JOB_SET_LIMITS, [job, BASE, FULL, 0, 0, 0]);
    // clearing a bit, any one of them, is ACCESS_DENIED and changes nothing (not even a limit the same record sets)
    for keep in [CHANNEL | VMO, CHANNEL | EVENT, VMO | EVENT, 0] {
        let mut rec = limits_policy(0, 0, 0, 0, keep);
        rec[..8].copy_from_slice(&7u64.to_le_bytes()); // (a different process limit)
        w.poke(BASE, &rec);
        assert_eq!(
            w.err(nr::JOB_SET_LIMITS, [job, BASE, FULL, 0, 0, 0]),
            Status::AccessDenied,
            "keeping {keep:#x}"
        );
        assert_eq!(
            mask_of(&mut w, job),
            CHANNEL | VMO | EVENT,
            "keeping {keep:#x}"
        );
        assert_eq!(
            w.ok(nr::JOB_INFO, [job, 0, 0, 0, 0, 0]).1,
            Some(NONE),
            "the refused call set no limit"
        );
    }
    // the rights come first: a handle without SET_LIMITS is ACCESS_DENIED whatever the record says, and a bad pointer is not looked at
    let weak = w.narrow(job, Rights::INSPECT);
    assert_eq!(
        w.err(nr::JOB_SET_LIMITS, [weak, 0, FULL, 0, 0, 0]),
        Status::AccessDenied
    );
    // a record that stops short of the word is a zero mask: refused here (it would clear), accepted on a job with none
    assert_eq!(
        w.err(nr::JOB_SET_LIMITS, [job, BASE, FULL - 8, 0, 0, 0]),
        Status::AccessDenied,
        "a short record clears the mask"
    );
    w.poke(BASE, &limits([NONE; 6]));
    let plain = w.ok(nr::JOB_CREATE, [root, BASE, 64, 0, 0, 0]).0.unwrap();
    assert_eq!(mask_of(&mut w, plain), 0);
    w.ok(nr::JOB_SET_LIMITS, [plain, BASE, 64, 0, 0, 0]);
    // the mask of the child of a denying job starts empty (the denial is the parent's, and inherited, not copied), and the child may add its own
    let parent_of_two = job;
    w.poke(BASE, &limits_policy(0, 0, 0, 0, 0));
    let child = w
        .ok(nr::JOB_CREATE, [parent_of_two, BASE, FULL, 0, 0, 0])
        .0
        .unwrap();
    assert_eq!(mask_of(&mut w, child), 0, "its own mask is its own");
    // job_create names the parent as the payer, and the parent's policy: JOB denied there
    let nojobs = {
        w.poke(BASE, &limits_policy(0, 0, 0, 0, abi::deny::JOB));
        w.ok(nr::JOB_CREATE, [root, BASE, FULL, 0, 0, 0]).0.unwrap()
    };
    w.poke(BASE, &limits([NONE; 6]));
    let live = w.jobs.live();
    assert_eq!(
        w.err(nr::JOB_CREATE, [nojobs, BASE, 64, 0, 0, 0]),
        Status::AccessDenied
    );
    assert_eq!(w.jobs.live(), live, "no job was made");
}
