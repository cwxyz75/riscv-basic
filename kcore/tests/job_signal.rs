//! T308: a job object's NO_PROCESSES (`kcore::ipc::sync_job_signals`): up exactly while the job and every job below it have no process, kept on
//! every job object of the job and of its ancestors, touched (so its waiters are looked at) only when it changes, never on a job beside the line
//! synced, and the list of job objects follows their lives.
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
        &mut Quota::new(jobs, kcore::job::Payer::unpoliced(JobId::ROOT)),
    )
    .unwrap();
    table.get(h).unwrap().obj
}

fn quiet(reg: &Kobjs, o: ObjId) -> bool {
    ipc::signals_of_object(reg, o).unwrap() & NO_PROCESSES != 0
}

thread_local! {
    static LAST: std::cell::RefCell<std::collections::BTreeMap<ObjId, u32>> = Default::default();
}

/// The objects whose stored signal word changed since the last call (what an observer of them would be woken for).
fn touched(reg: &mut Kobjs) -> Vec<ObjId> {
    let now: std::collections::BTreeMap<ObjId, u32> = reg
        .live_ids()
        .iter()
        .map(|&o| (o, reg.stored_signals(o).unwrap()))
        .collect();
    LAST.with(|l| {
        let mut l = l.borrow_mut();
        let v = now
            .iter()
            .filter(|(o, w)| l.get(o) != Some(w) && l.contains_key(o))
            .map(|(o, _)| *o)
            .collect();
        *l = now;
        v
    })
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
    assert_eq!(reg.tracked().count(), 4, "every job object is listed");
    // a new job object of an empty job has the signal from its creation
    for o in [p, p2, c, s] {
        assert!(quiet(&reg, o), "an empty job has no process");
    }
    let _ = touched(&mut reg);
    // a process below: the child and its ancestors fall, the sibling does not, and only what changed is touched
    jobs.charge(child, Resource::Processes, 1).unwrap();
    ipc::sync_job_signals(&mut reg, &mut jobs, child);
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
    ipc::sync_job_signals(&mut reg, &mut jobs, child);
    assert!(touched(&mut reg).is_empty());
    // a second process, in the parent: the last credit below does not raise the parent's
    jobs.charge(parent, Resource::Processes, 1).unwrap();
    jobs.credit(child, Resource::Processes, 1);
    ipc::sync_job_signals(&mut reg, &mut jobs, parent);
    ipc::sync_job_signals(&mut reg, &mut jobs, child);
    assert!(quiet(&reg, c), "the child job is empty again");
    assert!(
        !quiet(&reg, p) && !quiet(&reg, p2),
        "the parent still has a process"
    );
    jobs.credit(parent, Resource::Processes, 1);
    ipc::sync_job_signals(&mut reg, &mut jobs, parent);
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
            &mut Quota::new(&mut jobs, kcore::job::Payer::unpoliced(JobId::ROOT)),
        )
        .unwrap();
        handles.push(h);
    }
    // an event is not listed
    ipc::event_create(&mut reg, &mut table).unwrap();
    assert_eq!(reg.tracked().count(), 5);
    for h in handles.drain(..3) {
        table.close(&mut reg, h).unwrap();
    }
    assert_eq!(
        reg.tracked().count(),
        2,
        "a destroyed job object leaves the list"
    );
    for o in reg.tracked() {
        assert!(reg.is_alive(o));
    }
    // the signal of the ones left is still kept
    jobs.charge(j, Resource::Processes, 1).unwrap();
    ipc::sync_job_signals(&mut reg, &mut jobs, j);
    let listed: Vec<_> = reg.tracked().collect();
    for o in listed {
        assert!(!quiet(&reg, o));
    }
}

#[test]
fn a_sync_looks_only_at_the_line_of_the_job_named() {
    let mut reg = Kobjs::new();
    let mut table = HandleTable::new(100);
    let mut jobs = Jobs::new();
    let a = jobs.create(JobId::ROOT, Limits::UNLIMITED).unwrap();
    let b = jobs.create(JobId::ROOT, Limits::UNLIMITED).unwrap();
    let oa = job_object(&mut reg, &mut table, &mut jobs, a);
    let ob = job_object(&mut reg, &mut table, &mut jobs, b);
    let root = job_object(&mut reg, &mut table, &mut jobs, JobId::ROOT);
    let _ = touched(&mut reg);
    // a process in `b`, but only `a`'s line synced: `b`'s object is stale, the root's (on both lines) is right
    jobs.charge(b, Resource::Processes, 1).unwrap();
    ipc::sync_job_signals(&mut reg, &mut jobs, a);
    assert!(quiet(&reg, ob), "b's line was not synced");
    assert!(!quiet(&reg, root), "the root is on every line");
    assert!(quiet(&reg, oa));
    assert_eq!(touched(&mut reg), vec![root]);
    ipc::sync_job_signals(&mut reg, &mut jobs, b);
    assert!(!quiet(&reg, ob));
}
