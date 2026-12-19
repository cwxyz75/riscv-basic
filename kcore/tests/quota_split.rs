//! OD188 (KERNEL-V1-SPEC 4.7, amendment 2026-11-29): a refusal because the caller's job, or a job above it, is at one of its limits is
//! QUOTA; a refusal because the machine has no memory to give (frames, the kernel's object cap, the system-wide queued-data budget, the
//! job-slot backstop) is NO_MEMORY. One test per ledger kind, each with both sides: the same call, in a job at its limit and on a
//! machine that has run out, says the right one and changes nothing.
//!
//! Mutation check (by hand, T295): make `JobError::status` return NO_MEMORY for `Exceeded` and every "job" side here fails.
mod common;
use abi::status::Status;
use common::FakeMem;
use kcore::aspace::{AddressSpace, RegionError, VmoError, Vmos};
use kcore::frame::FrameDb;
use kcore::handle::HandleTable;
use kcore::ipc::{self, Quota};
use kcore::job::{JobError, JobId, Jobs, Limits, Resource};
use kcore::pagetable::{PageTable, Perms};
use kcore::Mm;

fn mm(frames: usize) -> Mm<FakeMem> {
    Mm {
        db: FrameDb::new(2000, frames),
        mem: FakeMem::default(),
    }
}

/// A job whose only limit is `set(&mut limits)`.
fn job_with(jobs: &mut Jobs, set: impl FnOnce(&mut Limits)) -> JobId {
    let mut l = Limits::UNLIMITED;
    set(&mut l);
    jobs.create(JobId::ROOT, l).unwrap()
}

#[test]
fn every_ledger_kind_over_its_limit_is_quota_and_the_job_count_backstop_is_no_memory() {
    let mut jobs = Jobs::new();
    type Setter = fn(&mut Limits);
    let kinds: [(Resource, Setter); 6] = [
        (Resource::Processes, |l| l.processes = 1),
        (Resource::Threads, |l| l.threads = 1),
        (Resource::Pages, |l| l.pages = 1),
        (Resource::Jobs, |l| l.jobs = 1),
        (Resource::Objects, |l| l.objects = 1),
        (Resource::IpcBytes, |l| l.ipc_bytes = 1),
    ];
    for (r, set) in kinds {
        let j = job_with(&mut jobs, set);
        // (the job's own limit, and an ancestor's: the child of a limited job meets the parent's limit)
        let child = jobs.create(j, Limits::UNLIMITED).unwrap();
        for who in [j, child] {
            let used = jobs.usage(who).unwrap();
            let e = jobs.charge(who, r, 2).unwrap_err();
            assert_eq!(e, JobError::Exceeded, "{r:?}");
            assert_eq!(e.status(), Status::Quota, "{r:?} at a limit is QUOTA");
            assert_eq!(jobs.usage(who).unwrap(), used, "{r:?}: nothing charged");
        }
    }
    // the system-wide backstop on the job slots (the directory's capacity: the objects backstop, KLIM1) is the machine's, not a job's
    let jobs = Jobs::with_capacity(300);
    let mut made = 0;
    let e = loop {
        match jobs.create(JobId::ROOT, Limits::UNLIMITED) {
            Ok(_) => made += 1,
            Err(e) => break e,
        }
        assert!(made <= jobs.capacity());
    };
    assert_eq!(e, JobError::TooManyJobs);
    assert_eq!(
        e.status(),
        Status::NoMemory,
        "a full job table is NO_MEMORY"
    );
    // and a job that is gone is neither
    assert_eq!(JobError::NoSuchJob.status(), Status::BadState);
}

#[test]
fn pages_a_commit_over_the_job_limit_is_quota_and_over_the_free_frames_no_memory() {
    let mut mm = mm(100);
    let mut vmos = Vmos::new();
    let mut jobs = Jobs::new();
    // the job side: 5 pages of limit, 8 asked, plenty of frames
    let j = job_with(&mut jobs, |l| l.pages = 5);
    let id = vmos
        .create_with(&mut jobs, 8, j, true, vmos.host_uids(1))
        .unwrap();
    let free = mm.db.free_count();
    assert_eq!(
        vmos.commit(&mut mm, &mut jobs, id.id, 0, 8),
        Err(VmoError::Quota)
    );
    assert_eq!(mm.db.free_count(), free, "nothing taken");
    // the machine side: no limit on the job, more pages asked than there are frames
    let rich = job_with(&mut jobs, |_| {});
    let big = vmos
        .create_with(&mut jobs, 400, rich, true, vmos.host_uids(1))
        .unwrap();
    assert_eq!(
        vmos.commit(&mut mm, &mut jobs, big.id, 0, 400),
        Err(VmoError::NoMemory)
    );
    assert_eq!(mm.db.free_count(), free, "nothing taken");
    assert_eq!(
        jobs.usage(rich).unwrap().get(Resource::Pages),
        0,
        "nothing charged"
    );
}

#[test]
fn objects_the_job_limit_is_quota_and_the_object_cap_no_memory() {
    let mut own_reg = kcore::ipc::KOwned::new();
    let mut reg = own_reg.cx();
    let mut table = HandleTable::new(4000);
    let mut jobs = Jobs::new();
    let j = job_with(&mut jobs, |l| l.objects = 2);
    let mut q = Quota::new(&mut jobs, kcore::job::Payer::unpoliced(j));
    ipc::channel_create_in(&mut reg, &mut table, &mut q).unwrap();
    assert_eq!(
        ipc::channel_create_in(&mut reg, &mut table, &mut q).err(),
        Some(Status::Quota)
    );
    assert_eq!(
        ipc::event_create_in(&mut reg, &mut table, &mut q).err(),
        Some(Status::Quota)
    );
    // the machine side: a job with no limit meets the kernel's object cap
    let live = reg.live();
    reg.set_caps(live + 1, 1 << 20);
    let mut q = Quota::uncharged(&mut jobs);
    ipc::event_create_in(&mut reg, &mut table, &mut q).unwrap();
    assert_eq!(
        ipc::event_create_in(&mut reg, &mut table, &mut q).err(),
        Some(Status::NoMemory),
        "the object cap is NO_MEMORY"
    );
}

#[test]
fn kernel_bytes_a_job_without_room_is_quota() {
    // (the kernel-byte limit is an eighth of the page limit in bytes: no page, no room for an object body; the machine side of kernel
    // bytes is the frames, `pages_...` above and the allocation-failure sweep)
    let mut own_reg = kcore::ipc::KOwned::new();
    let mut reg = own_reg.cx();
    let mut table = HandleTable::new(4000);
    let mut jobs = Jobs::new();
    let j = job_with(&mut jobs, |l| l.pages = 0);
    let mut q = Quota::new(&mut jobs, kcore::job::Payer::unpoliced(j));
    assert_eq!(
        ipc::event_create_in(&mut reg, &mut table, &mut q).err(),
        Some(Status::Quota)
    );
    assert_eq!(reg.live(), 0, "nothing made");
}

#[test]
fn ipc_bytes_the_job_limit_is_quota_and_the_system_budget_no_memory() {
    let mut own_reg = kcore::ipc::KOwned::new();
    let mut reg = own_reg.cx();
    let mut table = HandleTable::new(4000);
    let mut jobs = Jobs::new();
    let j = job_with(&mut jobs, |l| l.ipc_bytes = 100);
    let (a, _b) = {
        let mut q = Quota::new(&mut jobs, kcore::job::Payer::unpoliced(j));
        ipc::channel_create_in(&mut reg, &mut table, &mut q).unwrap()
    };
    let send =
        |reg: &mut kcore::ipc::Kobjs<'_>, table: &mut HandleTable, jobs: &mut Jobs, n: usize| {
            ipc::channel_write_in(reg, table, a, &vec![1u8; n], &[], jobs)
        };
    assert_eq!(
        send(&mut reg, &mut table, &mut jobs, 4000),
        Err(Status::Quota),
        "a message the job's queued-data limit cannot hold"
    );
    // the machine side: the system-wide budget is spent while the job has room
    let free_job = job_with(&mut jobs, |_| {});
    let (c, _d) = {
        let mut q = Quota::new(&mut jobs, kcore::job::Payer::unpoliced(free_job));
        ipc::channel_create_in(&mut reg, &mut table, &mut q).unwrap()
    };
    reg.set_caps(1 << 20, 1);
    assert_eq!(
        ipc::channel_write_in(&mut reg, &mut table, c, b"x", &[], &mut jobs),
        Err(Status::NoMemory),
        "the system-wide budget is NO_MEMORY"
    );
}

#[test]
fn handles_a_full_table_is_quota() {
    let mut own_reg = kcore::ipc::KOwned::new();
    let mut reg = own_reg.cx();
    let mut table = HandleTable::new(2);
    let mut jobs = Jobs::new();
    let mut q = Quota::uncharged(&mut jobs);
    ipc::channel_create_in(&mut reg, &mut table, &mut q).unwrap();
    for e in [
        ipc::channel_create_in(&mut reg, &mut table, &mut q).err(),
        ipc::event_create_in(&mut reg, &mut table, &mut q).err(),
        ipc::socket_create_in(&mut reg, &mut table, &mut q).err(),
    ] {
        assert_eq!(e, Some(Status::Quota), "a full handle table is QUOTA");
    }
    assert_eq!(reg.live(), 2, "nothing made");
}

#[test]
fn regions_the_jobs_limit_is_quota() {
    let mut mm = mm(100);
    let mut vmos = Vmos::new();
    let mut jobs = Jobs::new();
    let j = job_with(&mut jobs, |_| {});
    let id = vmos.create_in(&mut jobs, 8, j, vmos.host_uids(1)).unwrap();
    let mut a = AddressSpace::new(PageTable::new(&mut mm).unwrap());
    a.set_region_limit(1);
    let va = 0xffff_ffd0_0000_0000u64;
    a.map_region(&mut vmos, va, 2, id, 0, Perms::RW).unwrap();
    assert_eq!(
        a.map_region(&mut vmos, va + 8 * 4096, 2, id, 2, Perms::RW),
        Err(RegionError::Quota),
        "the job's limit on regions is QUOTA"
    );
}
