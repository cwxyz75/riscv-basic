//! T308: a job object's NO_PROCESSES (`kcore::ipc::sync_job_signals`): up exactly while the job and every job below it have no process, kept on
//! every job object of the job and of its ancestors, touched (so its waiters are looked at) only when it changes, and the list of job objects
//! follows their lives.
use abi::rights::Rights;
use abi::signals::NO_PROCESSES;
use kcore::handle::HandleTable;
use kcore::ipc::{self, Kobjs, Quota};
use kcore::job::{JobId, Jobs, Limits, Resource};
use kcore::object::ObjId;

fn job_object(reg: &mut Kobjs, table: &mut HandleTable, jobs: &mut Jobs, id: JobId) -> ObjId {
    jobs.retain(id);
    let h = ipc::job_object_create(
        reg,
        table,
        id,
        Rights::JOB,
        &mut Quota {
            jobs,
            job: Some(JobId::ROOT),
        },
    )
    .unwrap();
    table.get(h).unwrap().obj
}

fn quiet(reg: &Kobjs, o: ObjId) -> bool {
    ipc::signals_of_object(reg, o).unwrap() & NO_PROCESSES != 0
}

/// The objects the registry logged as touched since the last call.
fn touched(reg: &mut Kobjs) -> Vec<ObjId> {
    let d = reg.take_dirty();
    let v = d.items.iter().map(|&(o, _)| o).collect();
    reg.recycle_dirty(d);
    v
}

#[test]
fn no_processes_follows_the_count_of_the_job_and_everything_below_it() {
    let mut reg = Kobjs::new();
    let mut table = HandleTable::new(100);
    let mut jobs = Jobs::new();
    let parent = jobs.create(JobId::ROOT, Limits::UNLIMITED).unwrap();
    let child = jobs.create(parent, Limits::UNLIMITED).unwrap();
    let sibling = jobs.create(JobId::ROOT, Limits::UNLIMITED).unwrap();
    let p = job_object(&mut reg, &mut table, &mut jobs, parent);
    let p2 = job_object(&mut reg, &mut table, &mut jobs, parent); // (two objects of one job)
    let c = job_object(&mut reg, &mut table, &mut jobs, child);
    let s = job_object(&mut reg, &mut table, &mut jobs, sibling);
    assert_eq!(reg.tracked().len(), 4, "every job object is listed");
    // a new job object of an empty job has the signal from its creation
    for o in [p, p2, c, s] {
        assert!(quiet(&reg, o), "an empty job has no process");
    }
    let _ = touched(&mut reg);
    // a process below: the child and its ancestors fall, the sibling does not, and only what changed is touched
    jobs.charge(child, Resource::Processes, 1).unwrap();
    ipc::sync_job_signals(&mut reg, &jobs);
    assert!(!quiet(&reg, p) && !quiet(&reg, p2) && !quiet(&reg, c));
    assert!(quiet(&reg, s), "a job beside it is not affected");
    let mut t = touched(&mut reg);
    t.sort();
    let mut want = vec![p, p2, c];
    want.sort();
    assert_eq!(
        t, want,
        "exactly the objects whose signal changed are touched"
    );
    // nothing changed: nothing is touched
    ipc::sync_job_signals(&mut reg, &jobs);
    assert!(touched(&mut reg).is_empty());
    // a second process, in the parent: the last credit below does not raise the parent's
    jobs.charge(parent, Resource::Processes, 1).unwrap();
    jobs.credit(child, Resource::Processes, 1);
    ipc::sync_job_signals(&mut reg, &jobs);
    assert!(quiet(&reg, c), "the child job is empty again");
    assert!(
        !quiet(&reg, p) && !quiet(&reg, p2),
        "the parent still has a process"
    );
    jobs.credit(parent, Resource::Processes, 1);
    ipc::sync_job_signals(&mut reg, &jobs);
    assert!(quiet(&reg, p) && quiet(&reg, p2));
}

#[test]
fn the_list_of_job_objects_follows_their_lives() {
    let mut reg = Kobjs::new();
    let mut table = HandleTable::new(100);
    let mut jobs = Jobs::new();
    let j = jobs.create(JobId::ROOT, Limits::UNLIMITED).unwrap();
    let mut handles = vec![];
    for _ in 0..5 {
        jobs.retain(j);
        let h = ipc::job_object_create(
            &mut reg,
            &mut table,
            j,
            Rights::JOB,
            &mut Quota {
                jobs: &mut jobs,
                job: Some(JobId::ROOT),
            },
        )
        .unwrap();
        handles.push(h);
    }
    // an event is not listed
    ipc::event_create(&mut reg, &mut table).unwrap();
    assert_eq!(reg.tracked().len(), 5);
    for h in handles.drain(..3) {
        table.close(&mut reg, h).unwrap();
    }
    assert_eq!(
        reg.tracked().len(),
        2,
        "a destroyed job object leaves the list"
    );
    for &o in reg.tracked() {
        assert!(reg.is_alive(o));
    }
    // the signal of the ones left is still kept
    jobs.charge(j, Resource::Processes, 1).unwrap();
    ipc::sync_job_signals(&mut reg, &jobs);
    for &o in reg.tracked() {
        assert!(!quiet(&reg, o));
    }
}
