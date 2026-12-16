//! The job calls on the host (TS3b): `job_create`, `job_set_limits`, `object_get_info`'s JOB topic, with the error rows of SYSCALLS.md.
use abi::rights::Rights;
use abi::status::Status;
use abi::syscall as nr;
use kcore::ipc::{self, Quota};
use kcore::job::{JobId, Limits, Resource, UNLIMITED};
use ksys::wide_argument_error;

mod common;
use common::*;

/// A handle to the root job with `rights`.
fn root_handle(w: &mut World, rights: Rights) -> u64 {
    job_handle_in(
        &mut w.objs.cx(),
        &mut w.handles,
        &mut w.jobs,
        JobId::ROOT,
        rights,
    )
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
        let (used, lim) = w.job_pair(child, which);
        assert_eq!(lim, Some(limit), "limit {which}");
        assert!(used.is_some());
    }
    assert_eq!(
        w.job_pair(child, 7),
        (Some(4), Some(4)),
        "the processors online, in both registers"
    );
    assert!(w.job_pair(child, 6).0.is_some(), "the scheduling limits");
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
    let (used, _) = w.job_pair(one, 3);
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
        &mut w.objs.cx(),
        &mut w.handles,
        tiny,
        Rights::JOB,
        &mut Quota::new(&mut w.jobs, kcore::job::Payer::unpoliced(JobId::ROOT)),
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
    assert_eq!(w.job_pair(child, 0).1, Some(7));
}

/// T254 (OD213 (8)): the seventh word is the job's kernel-bytes limit; 0 is the derived default (the page limit times 512, no limit with no
/// page limit), which the JOB topic's kernel bytes reports as the limit in force; `job_set_limits` sets it and sets it back.
#[test]
fn the_kernel_bytes_limit_is_the_seventh_word_and_zero_derives_it() {
    let mut w = world();
    let root = root_handle(&mut w, Rights::JOB);
    w.poke(BASE, &limits([NONE, NONE, 100, NONE, NONE, NONE]));
    let child = w.ok(nr::JOB_CREATE, [root, BASE, 64, 0, 0, 0]).0.unwrap();
    assert_eq!(
        w.job_pair(child, 8).1,
        Some(100 * 512),
        "derived: the page limit times 512"
    );
    w.poke(BASE, &limits7([NONE, NONE, 100, NONE, NONE, NONE, 123_456]));
    w.ok(nr::JOB_SET_LIMITS, [child, BASE, 64, 0, 0, 0]);
    assert_eq!(
        w.job_pair(child, 8).1,
        Some(123_456),
        "its own, whatever the page limit"
    );
    assert_eq!(w.job_pair(child, 2).1, Some(100));
    w.poke(BASE, &limits([NONE; 6]));
    w.ok(nr::JOB_SET_LIMITS, [child, BASE, 64, 0, 0, 0]);
    assert_eq!(
        w.job_pair(child, 8).1,
        Some(NONE),
        "derived from no page limit: no limit"
    );
    // a child made with a limit of its own
    w.poke(BASE, &limits7([NONE, NONE, 1, NONE, NONE, NONE, 1 << 20]));
    let own = w.ok(nr::JOB_CREATE, [root, BASE, 64, 0, 0, 0]).0.unwrap();
    assert_eq!(w.job_pair(own, 8).1, Some(1 << 20));
}

#[test]
fn job_info_rows() {
    let mut w = world();
    let root = root_handle(&mut w, Rights::JOB);
    assert_eq!(w.job_record(0x999).unwrap_err(), Status::BadHandle);
    let (ch, _) = w.pair(nr::CHANNEL_CREATE);
    assert_eq!(w.job_record(ch).unwrap_err(), Status::WrongType);
    let manage_only = w.narrow(root, Rights::MANAGE);
    assert_eq!(w.job_record(manage_only).unwrap_err(), Status::AccessDenied);
    assert_eq!(
        w.info(root, abi::info::TOPICS).unwrap_err(),
        Status::InvalidArgs
    );
    // the usage counts what was made: a channel is two objects, charged to the job
    let before = w.job_pair(root, 4).0.unwrap();
    w.pair(nr::CHANNEL_CREATE);
    assert_eq!(w.job_pair(root, 4).0.unwrap(), before + 2);
}

#[test]
fn a_job_handle_is_a_full_register_and_a_value_that_names_nothing_is_bad_handle() {
    let mut w = world();
    for n in [nr::JOB_CREATE, nr::JOB_SET_LIMITS, nr::OBJECT_GET_INFO] {
        // (AB1: no width rule on a handle; the table refuses what it does not hold)
        assert_eq!(wide_argument_error(n, &[1 << 32, 0, 0, 0, 0, 0]), None);
    }
    for n in [nr::JOB_CREATE, nr::JOB_SET_LIMITS] {
        assert_eq!(w.err(n, [1 << 40 | 1, 0, 0, 0, 0, 0]), Status::BadHandle);
    }
    assert_eq!(w.job_record(1 << 40 | 1).unwrap_err(), Status::BadHandle);
}

/// SCHED-SMP-SPEC 4.5, 4.10: the JOB topic's real-time time is the RT time run in the current window against the budget, 10 the CPU time of the job and
/// the jobs below it; a reused slot starts from nothing.
#[test]
fn job_info_reports_rt_and_cpu_time_of_the_subtree() {
    let mut w = world();
    let root = root_handle(&mut w, Rights::JOB);
    w.poke(BASE, &limits([NONE; 6]));
    let a = w.ok(nr::JOB_CREATE, [root, BASE, 64, 0, 0, 0]).0.unwrap();
    let b = w.ok(nr::JOB_CREATE, [a, BASE, 64, 0, 0, 0]).0.unwrap();
    let ids = w.jobs.live_ids_whole_table();
    let (ja, jb) = (ids[1].index(), ids[2].index());
    assert_eq!(w.job_pair(a, 9), (Some(0), Some(100_000_000)));
    let (ta, tb) = (w.job_sched.tag(ja), w.job_sched.tag(jb));
    w.job_sched.charge(ta, 30_000_000, true, 40_000_000); // 30 ms of RT time in window 0
    w.job_sched.charge(tb, 5_000_000, false, 45_000_000); // 5 ms of ordinary time in the child
    assert_eq!(w.job_pair(a, 9).0, Some(30_000_000));
    assert_eq!(
        w.job_pair(a, 10),
        (Some(35_000_000), Some(0)),
        "the job and the child"
    );
    assert_eq!(w.job_pair(b, 10).0, Some(5_000_000), "the child alone");
    assert_eq!(w.job_pair(b, 9).0, Some(0), "the child ran no RT time");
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
    assert_eq!(w.jobs.live_ids_whole_table()[2].index(), 2);
    assert_eq!(w.job_pair(b, 10).0, Some(0));
    assert_eq!(w.job_pair(b, 9).0, Some(0));
}

/// PL8 (AC3: a field of the limits record): the region limit needs SET_LIMITS (as `job_set_limits` does), shows in the JOB topic's region limit as the effective limit (the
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
        w.job_pair(parent, 11),
        (Some(max), Some(max)),
        "no quota: the backstop"
    );
    w.poke(BASE, &limits_full(REGIONS, 100, 0, 0));
    w.ok(nr::JOB_SET_LIMITS, [parent, BASE, FULL, 0, 0, 0]);
    w.poke(BASE, &limits([NONE; 6]));
    let child = w.ok(nr::JOB_CREATE, [parent, BASE, 64, 0, 0, 0]).0.unwrap();
    assert_eq!(w.job_pair(child, 11).0, Some(100), "a child inherits");
    // a child's own limit may be lower, never higher than the parent's
    w.poke(BASE, &limits_full(REGIONS, 10, 0, 0));
    w.ok(nr::JOB_SET_LIMITS, [child, BASE, FULL, 0, 0, 0]);
    assert_eq!(w.job_pair(child, 11).0, Some(10));
    w.poke(BASE, &limits_full(REGIONS, 1 << 40, 0, 0));
    w.ok(nr::JOB_SET_LIMITS, [child, BASE, FULL, 0, 0, 0]);
    assert_eq!(w.job_pair(child, 11).0, Some(100));
    // a limit of zero is a limit: no region at all (the mask, not the value, says it is set)
    w.poke(BASE, &limits_full(REGIONS, 0, 0, 0));
    w.ok(nr::JOB_SET_LIMITS, [child, BASE, FULL, 0, 0, 0]);
    assert_eq!(w.job_pair(child, 11).0, Some(0));
    // the value of a field the mask does not set is ignored; a first-version record sets none, so it clears the limit
    w.poke(BASE, &limits_full(0, 5, 6, 7));
    w.ok(nr::JOB_SET_LIMITS, [child, BASE, FULL, 0, 0, 0]);
    assert_eq!(w.job_pair(child, 11).0, Some(100));
    assert_eq!(w.job_pair(child, 12).1, Some(NONE));
    w.poke(BASE, &limits_full(REGIONS, 3, 0, 0));
    w.ok(nr::JOB_SET_LIMITS, [child, BASE, FULL, 0, 0, 0]);
    w.poke(BASE, &limits([NONE; 6]));
    w.ok(nr::JOB_SET_LIMITS, [child, BASE, 64, 0, 0, 0]);
    assert_eq!(
        w.job_pair(child, 11).0,
        Some(100),
        "a record of the first version clears it"
    );
    // a job made with the limit has it
    w.poke(BASE, &limits_full(REGIONS, 9, 0, 0));
    let own = w
        .ok(nr::JOB_CREATE, [parent, BASE, FULL, 0, 0, 0])
        .0
        .unwrap();
    assert_eq!(w.job_pair(own, 11).0, Some(9));
    // the rights come first
    let weak = w.narrow(child, Rights::MANAGE);
    assert_eq!(
        w.err(nr::JOB_SET_LIMITS, [weak, BASE, FULL, 0, 0, 0]),
        Status::AccessDenied
    );
}

/// T318: the eighth word is the job's limit on large pages (`u64::MAX` none of its own, 0 none allowed), and the JOB topic's large pages reports the pages of LARGE VMOs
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
    assert_eq!(w.job_pair(child, 14), (Some(0), Some(1024)));
    // none of its own: u64::MAX
    w.poke(BASE, &words(NONE));
    w.ok(nr::JOB_SET_LIMITS, [child, BASE, 64, 0, 0, 0]);
    assert_eq!(w.job_pair(child, 14).1, Some(NONE));
    // none allowed: 0
    w.poke(BASE, &words(0));
    w.ok(nr::JOB_SET_LIMITS, [child, BASE, 64, 0, 0, 0]);
    assert_eq!(w.job_pair(child, 14).1, Some(0));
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
    let region_of = |w: &mut World, job: u64| w.job_pair(job, 11).0.unwrap();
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
        let id = w
            .objs
            .with_obj(e.obj, |o| match o {
                ipc::KObj::Job(j) => Some(j.id),
                _ => None,
            })
            .flatten()
            .expect("a job");
        w.jobs.limits(id).unwrap().deny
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
            w.job_pair(job, 0).1,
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

// ---- JBO1 (OD336, Q-JOBEXC (b)): a job is one kernel object ----

/// A new child of the job `parent` names, with no limits: its handle.
fn child_of(w: &mut World, parent: u64) -> u64 {
    w.poke(BASE, &limits([NONE; 6]));
    w.ok(nr::JOB_CREATE, [parent, BASE, 64, 0, 0, 0]).0.unwrap()
}

fn job_id(w: &World, h: u64) -> JobId {
    ipc::job_of(&w.objs, &w.handles, abi::Handle(h), Rights::NONE).unwrap()
}

fn obj_of(w: &World, h: u64) -> kcore::object::ObjId {
    w.handles.get(abi::Handle(h)).unwrap().obj
}

/// A process admitted to `job` as `ksys::process_create`'s admission counts it (`charge_create`): one in the job's `direct` (JBO1, from a resolved
/// handle or the caller's own job), its count and its use of the record.
fn process_in(w: &mut World, job: JobId) {
    ipc::job_direct_up(&mut w.objs.cx(), w.jobs.heads(), job).unwrap();
    w.jobs.charge(job, Resource::Processes, 1).unwrap();
    w.jobs.retain(job);
}

/// The end of that process, as the kernel's `teardown_end` makes it (`ksys::process_left_job`), and the cleanup of what it destroyed, settled.
fn process_ends(w: &mut World, job: JobId) {
    ksys::process_left_job(&mut w.objs.cx(), &mut w.jobs, job, |_| {});
    cleanup_keep(w);
    // (the charges of the objects destroyed go back, and with them the uses they held: a child job object is charged to its parent)
}

fn close(w: &mut World, h: u64) {
    w.ok(nr::HANDLE_CLOSE, [h, 0, 0, 0, 0, 0]);
    cleanup_keep(w);
}

/// JBO1: every handle to a job names its one object: the one `job_create` returns, a duplicate, and a handle moved through a channel into another
/// process's table all report one koid; and the root job's handles the kernel gives each program (`ksys::roots::give_root_job`) name the root's one
/// object, made once at boot.
#[test]
fn every_handle_to_a_job_is_one_object() {
    let mut w = world();
    let root = root_handle(&mut w, Rights::JOB);
    let j = child_of(&mut w, root);
    let koid = w.basic_record(j).unwrap().koid;
    let dup = w.narrow(j, Rights::JOB);
    assert_eq!(w.basic_record(dup).unwrap().koid, koid, "a duplicate");
    // a transfer: `dup` written to a channel whose other end is in a second process's table, and read there
    let (x, y) = w.pair(nr::CHANNEL_CREATE);
    let mut other = kcore::handle::HandleTable::new(64);
    let end = w
        .handles
        .remove_for_transfer(&mut w.objs, abi::Handle(y))
        .unwrap();
    let y = other.insert(&mut w.objs, end.obj, end.rights).unwrap();
    w.poke(BASE, &[7]);
    w.poke(BASE + 0xF000, &dup.to_le_bytes());
    w.ok(nr::CHANNEL_WRITE, [x, BASE, 1, BASE + 0xF000, 1, 0]);
    std::mem::swap(&mut w.handles, &mut other);
    let (_, nh) = w.ok(
        nr::CHANNEL_READ,
        [y.0, BASE + 0x8000, 64, BASE + 0xE000, 8, 0],
    );
    assert_eq!(nh, Some(1));
    let moved = u64::from_le_bytes(w.peek(BASE + 0xE000, 8).try_into().unwrap());
    assert_eq!(
        w.basic_record(moved).unwrap().koid,
        koid,
        "a handle moved to another process"
    );
    for h in [moved, y.0] {
        w.ok(nr::HANDLE_CLOSE, [h, 0, 0, 0, 0, 0]);
    }
    std::mem::swap(&mut w.handles, &mut other);
    assert_eq!(w.basic_record(j).unwrap().koid, koid);

    // the root job: its object made once (as at boot), and each program's handle a new name for it
    let mut w = world();
    let made = ksys::roots::make_root_job(&mut w.objs.cx(), &mut w.jobs).unwrap();
    let a = ksys::roots::give_root_job(
        &mut w.objs.cx(),
        &mut w.handles,
        w.jobs.heads(),
        made,
        Rights::JOB,
    )
    .unwrap();
    let b = ksys::roots::give_root_job(
        &mut w.objs.cx(),
        &mut w.handles,
        w.jobs.heads(),
        made,
        Rights::JOB,
    )
    .unwrap();
    assert_ne!(a, b, "two handles");
    assert_eq!(obj_of(&w, a.0), made);
    assert_eq!(obj_of(&w, b.0), made, "to one object");
    assert_eq!(
        w.basic_record(a.0).unwrap().koid,
        w.basic_record(b.0).unwrap().koid
    );
    // (the kernel's permanent reference: the object outlives every handle the programs had)
    close(&mut w, a.0);
    close(&mut w, b.0);
    assert!(w.objs.is_alive(made));
    assert_eq!(w.objs.refs(made), Some(1), "the kernel's reference alone");
    assert_eq!(w.jobs.heads().obj(JobId::ROOT), Some(made));
}

/// JBO1 (3): the job object lives while a process of the job does, with no handle: the structure reference, the object's one reference once the
/// handles are closed; when the process ends the object is destroyed, its record freed with its last use, and its parent's count back.
#[test]
fn a_job_with_a_process_and_no_handle_keeps_its_object() {
    let mut w = world();
    let root = root_handle(&mut w, Rights::JOB);
    let before = w.jobs.heads().direct(JobId::ROOT);
    let j = child_of(&mut w, root);
    let (id, o) = (job_id(&w, j), obj_of(&w, j));
    assert_eq!(
        w.jobs.heads().direct(JobId::ROOT),
        before + 1,
        "a live child job object counts in its parent"
    );
    process_in(&mut w, id);
    assert_eq!(w.jobs.heads().direct(id), 1);
    let dup = w.narrow(j, Rights::JOB);
    close(&mut w, j);
    close(&mut w, dup);
    assert!(w.objs.is_alive(o), "a job with a process keeps its object");
    assert_eq!(w.objs.refs(o), Some(1), "the structure reference alone");
    assert_eq!(w.jobs.heads().obj(id), Some(o));
    process_ends(&mut w, id);
    assert!(
        !w.objs.is_alive(o),
        "the last holder gone, the object is destroyed"
    );
    assert_eq!(w.jobs.heads().obj(id), None);
    assert!(
        w.jobs.usage(id).is_none(),
        "its record went with its last use"
    );
    assert_eq!(w.jobs.heads().direct(id), 0);
    assert_eq!(
        w.jobs.heads().direct(JobId::ROOT),
        before,
        "the parent's count is back"
    );
}

/// JBO1 (3): a live child job object keeps its parent's object: G, P below it, C below P with a process; P's handles closed, P's object lives until
/// C's object goes (C's handle closed and its process ended), then goes in turn; G's count is back.
#[test]
fn a_child_job_object_keeps_its_parent_object() {
    let mut w = world();
    let root = root_handle(&mut w, Rights::JOB);
    let g = child_of(&mut w, root);
    let p = child_of(&mut w, g);
    let c = child_of(&mut w, p);
    let (gid, pid, cid) = (job_id(&w, g), job_id(&w, p), job_id(&w, c));
    let (po, co) = (obj_of(&w, p), obj_of(&w, c));
    assert_eq!(w.jobs.heads().direct(gid), 1, "P's object counts in G");
    process_in(&mut w, cid);
    close(&mut w, p);
    assert!(w.objs.is_alive(po), "C's object keeps P's");
    assert_eq!(w.objs.refs(po), Some(1));
    assert_eq!(w.jobs.heads().direct(pid), 1);
    close(&mut w, c);
    assert!(
        w.objs.is_alive(co) && w.objs.is_alive(po),
        "C's process keeps C's object, and so P's"
    );
    process_ends(&mut w, cid);
    assert!(!w.objs.is_alive(co), "C's object goes with its process");
    assert!(!w.objs.is_alive(po), "and P's with C's");
    assert!(w.jobs.usage(cid).is_none(), "C's record is freed at once");
    w.jobs.unlink_pending(usize::MAX); // (the collector's step: C leaves P's list, and C's hold on P goes)
    assert!(w.jobs.usage(pid).is_none(), "P's record freed in turn");
    assert_eq!(w.jobs.heads().direct(gid), 0, "G's count is back");
    assert!(w.objs.is_alive(obj_of(&w, g)), "G keeps its handle");
}

/// A handle in process 1's table to `job`'s object (made if it has none).
fn job_handle_of(w: &mut common::procs::ProcWorld, job: JobId) -> u64 {
    let p = w.us.shared.procs.get(&1).unwrap();
    job_handle_in(
        &mut kcore::ipc::Kobjs::new(&w.us.shared.reg, &mut w.us.sec),
        p.handles.held_mut(),
        &mut w.jobs,
        job,
        Rights::JOB,
    )
}

/// Process 1 closes `h` (0: none), and the objects destroyed are cleaned up as the kernel's `bury` does.
fn close_in(w: &mut common::procs::ProcWorld, h: u64) {
    if h != 0 {
        let p = w.us.shared.procs.get(&1).unwrap();
        p.handles
            .held_mut()
            .close(
                &mut kcore::ipc::Kobjs::new(&w.us.shared.reg, &mut w.us.sec),
                abi::Handle(h),
            )
            .unwrap();
    }
    for dead in w.us.objs().take_cleanups() {
        if let kcore::ipc::KObj::Job(j) = dead {
            ksys::job_object_destroyed(&mut w.us, &mut w.jobs, &j);
        }
    }
}

fn create_in(w: &mut common::procs::ProcWorld, h: u64) -> Result<u64, Status> {
    ksys::process_create(
        &mut w.us,
        &mut w.mm,
        &mut w.jobs,
        &w.kernel,
        true,
        1,
        abi::user::STACK_ARENA_BASE,
        [h, 0, 0, 0, 0, 0],
    )
}

/// JBO1 (3), owner answer 12: `process_create(J)` against the close of J's last handle is linearized at the handle's lookup. The admission's lookup
/// and its reference on J's object are one section (the kernel's `OBJ0` section around the creation, `&mut UserState` here: a close on another hart
/// takes the handle out under the caller's `HT`, and a job object's last release is the full path's, under `OBJ0`), so the two orders are the race:
/// the close first, and the creation is BAD_HANDLE with nothing taken; the creation first, and it succeeds and J's object lives, with no handle,
/// until its process ends. Nothing leaks either way. (The lock-free count under real interleavings is `kcore/tests/job_head_concurrency.rs`.)
#[test]
fn a_creation_racing_the_last_close_of_its_job_succeeds() {
    // the close first
    let mut w = common::procs::world(400);
    let id = w.jobs.create(JobId::ROOT, Limits::UNLIMITED).unwrap();
    let h = job_handle_of(&mut w, id);
    w.jobs.release(id); // (the object holds the record)
    let o = {
        let p = w.us.shared.procs.get(&1).unwrap();
        p.handles.held_ref().get(abi::Handle(h)).unwrap().obj
    };
    close_in(&mut w, h);
    assert!(!w.us.objs().is_alive(o));
    let procs = w.us.procs.len();
    assert_eq!(create_in(&mut w, h), Err(Status::BadHandle));
    assert_eq!(w.us.procs.len(), procs, "no process");
    assert!(
        w.jobs.usage(id).is_none(),
        "the job's record went with its object, and nothing took it again"
    );
    assert_eq!(w.jobs.heads().direct(id), 0);

    // the creation first
    let mut w = common::procs::world(400);
    let id = w.jobs.create(JobId::ROOT, Limits::UNLIMITED).unwrap();
    let h = job_handle_of(&mut w, id);
    w.jobs.release(id);
    let o = {
        let p = w.us.shared.procs.get(&1).unwrap();
        p.handles.held_ref().get(abi::Handle(h)).unwrap().obj
    };
    let ph = create_in(&mut w, h).unwrap();
    assert_eq!(
        w.jobs.heads().direct(id),
        1,
        "the process counts in its job"
    );
    close_in(&mut w, h);
    assert!(w.us.objs().is_alive(o), "the job lives on for its process");
    assert_eq!(
        w.us.objs().refs(o),
        Some(1),
        "on its structure reference alone"
    );
    assert_eq!(w.jobs.usage(id).unwrap().processes, 1);
    // the process ends (the host's teardown: its record and object go, its charges come back, then `process_left_job` as `teardown_end`): the job's
    // object goes with it, and nothing is left
    let pid = koid_in(&w, ph);
    drop(w.us.procs.remove(&pid).expect("the new process"));
    close_in(&mut w, ph);
    w.jobs.remove_member(id, pid);
    w.jobs.credit_frames(id, 1);
    w.jobs
        .credit(id, Resource::KernelBytes, kcore::job::PROCESS_RECORD_BYTES);
    ksys::process_left_job(&mut w.us.objs(), &mut w.jobs, id, |_| {});
    close_in(&mut w, 0);
    assert!(
        !w.us.objs().is_alive(o),
        "the job's object went with its process"
    );
    assert_eq!(w.jobs.heads().direct(id), 0);
    assert_eq!(w.jobs.heads().obj(id), None);
    assert!(
        w.jobs.usage(id).is_none(),
        "and its record with its last use"
    );
}

/// The koid of what process 1's handle `h` names (its process id, for a process).
fn koid_in(w: &common::procs::ProcWorld, h: u64) -> u64 {
    let p = w.us.shared.procs.get(&1).unwrap();
    let o = p.handles.held_ref().get(abi::Handle(h)).unwrap().obj;
    w.us.reg.koid(o).unwrap()
}

/// JBO1 (3): every refusal of `process_create` after its admission gives the job's count back, through each give-back arm: the charges refused
/// (`charge_create`), the build refused (`process_create_unbuilt`), the publish refused (`undo_publish`); and the count of a job whose structure
/// reference already exists is left as it was. Run with the count at 0 (a missing give-back leaves 1 and a reference) and at 1 (a doubled one drops
/// it to 0 and the structure reference with it).
#[test]
fn every_refusal_after_the_process_admission_gives_the_count_back() {
    for counted in [false, true] {
        for arm in ["charge", "publish", "build"] {
            let mut w = common::procs::world(400);
            let bytes = match arm {
                // room for the record, a byte short of the root table's frame: the admission's charges refuse
                "charge" => kcore::job::PROCESS_RECORD_BYTES + 4095,
                // room for the record and the root table, not the object body: the publish refuses
                "publish" => kcore::job::PROCESS_RECORD_BYTES + 4096,
                _ => u64::MAX,
            };
            let id = w
                .jobs
                .create(
                    JobId::ROOT,
                    Limits {
                        kernel_bytes: bytes,
                        ..Limits::UNLIMITED
                    },
                )
                .unwrap();
            let h = job_handle_of(&mut w, id);
            let o = {
                let p = w.us.shared.procs.get(&1).unwrap();
                p.handles.held_ref().get(abi::Handle(h)).unwrap().obj
            };
            if counted {
                // (a process already counted, as a stand-in: the structure reference exists)
                ipc::job_direct_up(&mut w.us.objs(), w.jobs.heads(), id).unwrap();
            }
            if arm == "build" {
                // (no frame for the page table: the build refuses after the charges)
                while w.mm.db.alloc().is_some() {}
            }
            let before = (w.jobs.heads().direct(id), w.us.objs().refs(o));
            let want = if arm == "build" {
                Status::NoMemory
            } else {
                Status::Quota
            };
            assert_eq!(create_in(&mut w, h), Err(want), "{arm}");
            assert_eq!(
                (w.jobs.heads().direct(id), w.us.objs().refs(o)),
                before,
                "{arm} (counted {counted}): the count and the references are as they were"
            );
            assert_eq!(w.jobs.usage(id).unwrap().processes, 0, "{arm}");
        }
    }
}

/// JBO1 (3): every refusal of `job_create` after its admission (the limits record refused, the parent's policy, the parent's quota of jobs) gives the
/// parent's count back, with the count at 0 and at 1.
#[test]
fn every_refusal_after_the_job_admission_gives_the_count_back() {
    for counted in [false, true] {
        let mut w = world();
        let root = root_handle(&mut w, Rights::JOB);
        w.poke(BASE, &limits_policy(0, 0, 0, 0, abi::deny::JOB));
        let denying = w.ok(nr::JOB_CREATE, [root, BASE, FULL, 0, 0, 0]).0.unwrap();
        // no room for a job below
        w.poke(BASE, &limits([NONE, NONE, NONE, 0, NONE, NONE]));
        let full = w.ok(nr::JOB_CREATE, [root, BASE, 64, 0, 0, 0]).0.unwrap();
        let plain = child_of(&mut w, root);
        for (parent, size, want) in [
            (plain, 7, Status::InvalidArgs),
            (denying, 64, Status::AccessDenied),
            (full, 64, Status::Quota),
        ] {
            let (id, o) = (job_id(&w, parent), obj_of(&w, parent));
            if counted && w.jobs.heads().direct(id) == 0 {
                process_in(&mut w, id);
            }
            let before = (w.jobs.heads().direct(id), w.objs.refs(o));
            w.poke(BASE, &limits([NONE; 6]));
            assert_eq!(w.err(nr::JOB_CREATE, [parent, BASE, size, 0, 0, 0]), want);
            assert_eq!(
                (w.jobs.heads().direct(id), w.objs.refs(o)),
                before,
                "{want:?} (counted {counted}): the parent's count and references are as they were"
            );
        }
    }
}

// ---- LGS3: NO_PROCESSES with no lock in the common case ----

/// A slot store that counts the takes of one slot's lock (`OBJ`, its two forms and its second lock), over the host's store: the "counting `Kobjs`"
/// of LGS3's acceptance.
struct CountingCells {
    inner: std::sync::Arc<dyn kcore::object::SlotCells<kcore::ipc::KObj>>,
    watched: std::sync::atomic::AtomicU64,
    takes: std::sync::atomic::AtomicU64,
}

impl CountingCells {
    fn note(&self, i: u32) {
        if self.watched.load(std::sync::atomic::Ordering::Relaxed) == u64::from(i) {
            self.takes
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        }
    }
}

impl kcore::object::SlotCells<kcore::ipc::KObj> for CountingCells {
    fn len(&self) -> usize {
        self.inner.len()
    }
    fn take_free(&self) -> Option<u32> {
        self.inner.take_free()
    }
    fn give_free(&self, i: u32) {
        self.inner.give_free(i)
    }
    fn retire_free(&self, i: u32) {
        self.inner.retire_free(i)
    }
    fn chunks(&self) -> usize {
        self.inner.chunks()
    }
    fn published(&self, i: u32) -> Option<u64> {
        self.inner.published(i)
    }
    fn publish(&self, i: u32, gen: u64, live: bool) {
        self.inner.publish(i, gen, live)
    }
    fn mark(&self, i: u32) -> u64 {
        self.inner.mark(i)
    }
    fn swap_mark(&self, i: u32, m: u64) -> u64 {
        self.inner.swap_mark(i, m)
    }
    fn cas_mark(&self, i: u32, cur: u64, new: u64) -> bool {
        self.inner.cas_mark(i, cur, new)
    }
    fn aux(&self, i: u32, f: &mut dyn FnMut(&kcore::object::Aux)) {
        self.inner.aux(i, f)
    }
    fn with(&self, i: u32, f: &mut dyn FnMut(&mut kcore::object::Slot<kcore::ipc::KObj>)) {
        self.note(i);
        self.inner.with(i, f)
    }
    fn with2(
        &self,
        lo: u32,
        hi: u32,
        f: &mut dyn FnMut(
            &mut kcore::object::Slot<kcore::ipc::KObj>,
            &mut kcore::object::Slot<kcore::ipc::KObj>,
        ),
    ) {
        self.note(lo);
        self.note(hi);
        self.inner.with2(lo, hi, f)
    }
    fn with_qcell(
        &self,
        i: u32,
        f: &mut dyn FnMut(
            &mut kcore::object::QCell<<kcore::ipc::KObj as kcore::object::Object>::Q>,
        ),
    ) {
        self.note(i);
        self.inner.with_qcell(i, f)
    }
}

/// LGS3 (NO_PROCESSES with no lock in the common case): 1,000 process creations and ends in a job that keeps one process take no `OBJ` of the job's
/// object, nor of the root job's: each level's flag already shows what the count says (`JobHeads::sync_np` skips it), so only a change of the flag
/// takes its object. The controls: the job's first process and its last end take the object (the flag changes, and the job's structure reference
/// with the first count in its `direct`).
#[test]
fn process_churn_in_a_job_with_a_process_takes_no_obj_of_its_job_object() {
    let mut w = world();
    let cells = std::sync::Arc::new(CountingCells {
        inner: ksys::host_cells(),
        watched: std::sync::atomic::AtomicU64::new(u64::MAX),
        takes: std::sync::atomic::AtomicU64::new(0),
    });
    w.objs = kcore::ipc::KOwned::with(kcore::object::Registry::with_cells(cells.clone()));
    let root = root_handle(&mut w, Rights::JOB);
    let child = child_of(&mut w, root);
    let id = job_id(&w, child);
    let o = obj_of(&w, child);
    let root_obj = obj_of(&w, root);
    let takes_of = |w: &mut World, watch: kcore::object::ObjId, f: &mut dyn FnMut(&mut World)| {
        cells
            .watched
            .store(watch.to_words()[0], std::sync::atomic::Ordering::Relaxed);
        cells.takes.store(0, std::sync::atomic::Ordering::Relaxed);
        f(w);
        cells
            .watched
            .store(u64::MAX, std::sync::atomic::Ordering::Relaxed);
        cells.takes.load(std::sync::atomic::Ordering::Relaxed)
    };
    let no_processes = |w: &World, o: kcore::object::ObjId| {
        w.objs
            .with_obj(o, |x| match x {
                kcore::ipc::KObj::Job(j) => j.no_processes,
                _ => panic!("a job's object"),
            })
            .unwrap()
    };
    // the control: the first process lowers the job's flag, under its object's `OBJ`
    let first = takes_of(&mut w, o, &mut |w| {
        process_in(w, id);
        ipc::sync_job_signals(&mut w.objs.cx(), &mut w.jobs, id);
    });
    assert!(!no_processes(&w, o), "the job has a process");
    assert_eq!(
        first, 2,
        "the job's object taken for its structure reference (JBO1: the first count in its `direct`) and for the flag's change"
    );
    // 1,000 more come and go, the first staying: no take of the job's object, nor of the root's
    for watch in [o, root_obj] {
        let n = takes_of(&mut w, watch, &mut |w| {
            for _ in 0..1000 {
                process_in(w, id);
                ipc::sync_job_signals(&mut w.objs.cx(), &mut w.jobs, id);
                process_ends(w, id);
            }
        });
        assert_eq!(
            n, 0,
            "takes of {watch:?} by 1,000 creations and ends beside a process that stays"
        );
    }
    assert!(!no_processes(&w, o), "the job still has its process");
    // the control's other half: the last end raises the flag, one take
    let last = takes_of(&mut w, o, &mut |w| process_ends(w, id));
    assert!(last >= 1, "the flag's change took the job's object");
    assert!(no_processes(&w, o), "the job has no process");
}
