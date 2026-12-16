//! MM5: an object's body is charged to its creator's kernel bytes, with the object, and credited when the object is destroyed.
use abi::status::Status;
use kcore::handle::HandleTable;
use kcore::ipc::{self, Quota, OBJECT_BYTES};
use kcore::job::{JobId, Jobs, Limits, Resource};

fn used(jobs: &Jobs, job: JobId) -> u64 {
    jobs.usage(job).unwrap().get(Resource::KernelBytes)
}

#[test]
fn object_bodies_are_charged_refused_at_the_derived_limit_and_credited_back() {
    let mut own_reg = kcore::ipc::KOwned::new();
    let mut reg = own_reg.cx();
    let mut table = HandleTable::new(4000);
    let mut jobs = Jobs::new();
    // a channel end holds its body and what its two maps keep (KLIM6: `CHANNEL_RECORD_BYTES`): a kernel-byte limit of pages * 512 that admits four pairs
    let per_pair = 2 * (OBJECT_BYTES + ipc::CHANNEL_RECORD_BYTES);
    let mut l = Limits::UNLIMITED;
    l.pages = 4 * per_pair / 512 + 1;
    let limit = l.pages * 512;
    let j = jobs.create(JobId::ROOT, l).unwrap();
    let cap = limit / per_pair; // pairs the limit admits
    assert!(
        cap >= 2,
        "the limit admits a few pairs ({cap} of {per_pair} bytes)"
    );
    let mut made = vec![];
    loop {
        let mut q = Quota::new(&mut jobs, kcore::job::Payer::unpoliced(j));
        match ipc::channel_create_in(&mut reg, &mut table, &mut q) {
            Ok(pair) => made.push(pair),
            Err(e) => {
                assert_eq!(e, Status::Quota);
                break;
            }
        }
        assert!(made.len() < 1000);
    }
    // a channel is two objects
    assert_eq!(made.len() as u64, cap, "refused exactly at the limit");
    assert_eq!(used(&jobs, j), made.len() as u64 * per_pair);
    assert!(used(&jobs, j) <= limit);
    assert_eq!(
        used(&jobs, JobId::ROOT),
        used(&jobs, j),
        "the parent sees it"
    );
    for (a, b) in made {
        table.close(&mut reg, a).unwrap();
        table.close(&mut reg, b).unwrap();
    }
    assert_eq!(used(&jobs, j), 0, "everything comes back");
    assert_eq!(used(&jobs, JobId::ROOT), 0);
}

#[test]
fn an_ancestors_limit_refuses_the_object_and_a_job_record_outlives_its_credit() {
    let mut own_reg = kcore::ipc::KOwned::new();
    let mut reg = own_reg.cx();
    let mut table = HandleTable::new(4000);
    let mut jobs = Jobs::new();
    let mut tight = Limits::UNLIMITED;
    let per_pair = 2 * (OBJECT_BYTES + ipc::CHANNEL_RECORD_BYTES);
    tight.pages = 2 * per_pair / 512 + 1; // two pairs and a bit of kernel bytes
    let limit = tight.pages * 512;
    let parent = jobs.create(JobId::ROOT, tight).unwrap();
    let child = jobs.create(parent, Limits::UNLIMITED).unwrap(); // no limit of its own
    let mut made = vec![];
    loop {
        let mut q = Quota::new(&mut jobs, kcore::job::Payer::unpoliced(child));
        match ipc::channel_create_in(&mut reg, &mut table, &mut q) {
            Ok(pair) => made.push(pair),
            Err(e) => {
                assert_eq!(e, Status::Quota, "the parent's limit stops the child");
                break;
            }
        }
        assert!(made.len() < 1000);
    }
    assert!(!made.is_empty());
    assert!(used(&jobs, parent) <= limit);
    // the creator lets go of the job; the objects still hold it (and their charge) until their credits are applied
    jobs.release(child);
    assert!(jobs.exists(child), "live objects keep the job record");
    for (a, b) in made {
        table.close(&mut reg, a).unwrap();
        table.close(&mut reg, b).unwrap();
    }
    assert!(!jobs.exists(child), "the last credit released the job");
    assert_eq!(used(&jobs, parent), 0);
}

/// IPF2: a port's state (the 64 lists of its waiters) is heap memory of its own: it is charged to the creating job with the body, refused with QUOTA when
/// the job has room for the body alone, and credited with it.
#[test]
fn a_ports_state_is_charged_with_it_refused_and_credited_back() {
    let mut own_reg = kcore::ipc::KOwned::new();
    let mut reg = own_reg.cx();
    let mut table = HandleTable::new(64);
    let mut jobs = Jobs::new();
    let state = ipc::port_record_bytes();
    assert!(state > 0);
    let j = jobs.create(JobId::ROOT, Limits::UNLIMITED).unwrap();
    let h = {
        let mut q = Quota::new(&mut jobs, kcore::job::Payer::unpoliced(j));
        ipc::port_create_in(&mut reg, &mut table, &mut q).unwrap()
    };
    assert_eq!(used(&jobs, j), OBJECT_BYTES + state);
    table.close(&mut reg, h).unwrap();
    assert_eq!(used(&jobs, j), 0, "the credit is the charge");

    // room for the body and not for the state
    let mut l = Limits::UNLIMITED;
    l.pages = OBJECT_BYTES.div_ceil(512);
    assert!(l.pages * 512 < OBJECT_BYTES + state);
    let small = jobs.create(JobId::ROOT, l).unwrap();
    let mut q = Quota::new(&mut jobs, kcore::job::Payer::unpoliced(small));
    assert_eq!(
        ipc::port_create_in(&mut reg, &mut table, &mut q),
        Err(Status::Quota)
    );
    assert_eq!(used(&jobs, small), 0);
    assert_eq!(jobs.usage(small).unwrap().get(Resource::Objects), 0);
}
