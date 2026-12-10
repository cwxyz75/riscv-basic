//! T308: a job object's NO_PROCESSES (`kcore::ipc::sync_job_signals`): up exactly while the job and every job below it have no process, kept on
//! the one object of the job and of each of its ancestors (JBO1: found through the job heads, no list of job objects), touched (so its waiters are
//! looked at) only when it changes, never on a job beside the line synced.
use abi::rights::Rights;
use abi::signals::NO_PROCESSES;
use kcore::handle::HandleTable;
use kcore::ipc::{self, Quota};
use kcore::job::{JobId, Jobs, Limits, Resource};
use kcore::object::ObjId;

/// The one object of `id` (JBO1), a live child job object of its parent: one in the parent's `direct`, as `job_create` takes it.
fn job_object(
    reg: &mut kcore::ipc::Kobjs<'_>,
    table: &mut HandleTable,
    jobs: &mut Jobs,
    id: JobId,
) -> ObjId {
    if let Some(p) = jobs.heads().parent(id) {
        ipc::job_direct_up(reg, jobs.heads(), p).unwrap();
    }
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

fn quiet(reg: &kcore::object::Registry<kcore::ipc::KObj>, o: ObjId) -> bool {
    ipc::signals_of_object(reg, o).unwrap() & NO_PROCESSES != 0
}

thread_local! {
    static LAST: std::cell::RefCell<std::collections::BTreeMap<ObjId, u32>> = Default::default();
}

/// The objects whose stored signal word changed since the last call (what an observer of them would be woken for).
fn touched(reg: &mut kcore::ipc::Kobjs<'_>) -> Vec<ObjId> {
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
    let mut own_reg = kcore::ipc::KOwned::new();
    let mut reg = own_reg.cx();
    let mut table = HandleTable::new(100);
    let mut jobs = Jobs::new();
    let parent = jobs.create(JobId::ROOT, Limits::UNLIMITED).unwrap();
    let child = jobs.create(parent, Limits::UNLIMITED).unwrap();
    let sibling = jobs.create(JobId::ROOT, Limits::UNLIMITED).unwrap();
    let p = job_object(&mut reg, &mut table, &mut jobs, parent);
    let c = job_object(&mut reg, &mut table, &mut jobs, child);
    let s = job_object(&mut reg, &mut table, &mut jobs, sibling);
    // a new job object of an empty job has the signal from its creation
    for o in [p, c, s] {
        assert!(quiet(&reg, o), "an empty job has no process");
    }
    let _ = touched(&mut reg);
    // a process below: the child and its ancestors fall, the sibling does not, and only what changed is touched
    jobs.charge(child, Resource::Processes, 1).unwrap();
    ipc::sync_job_signals(&mut reg, &mut jobs, child);
    assert!(!quiet(&reg, p) && !quiet(&reg, c));
    assert!(quiet(&reg, s), "a job beside it is not affected");
    let mut t = touched(&mut reg);
    t.sort();
    let mut want = vec![p, c];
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
    assert!(!quiet(&reg, p), "the parent still has a process");
    jobs.credit(parent, Resource::Processes, 1);
    ipc::sync_job_signals(&mut reg, &mut jobs, parent);
    assert!(quiet(&reg, p));
}

/// JBO1 (OD336): a job has one object, named by its head, and the signal is kept on it with no list of job objects: the registry tracks no job object,
/// a second object for the job is refused, every handle to the job names the one object, and the head forgets it when it goes.
#[test]
fn no_processes_is_kept_on_the_one_object_through_the_heads() {
    let mut own_reg = kcore::ipc::KOwned::new();
    let mut reg = own_reg.cx();
    let mut table = HandleTable::new(100);
    let mut jobs = Jobs::new();
    let j = jobs.create(JobId::ROOT, Limits::UNLIMITED).unwrap();
    ipc::job_direct_up(&mut reg, jobs.heads(), JobId::ROOT).unwrap();
    let h1 = ipc::job_object_create(
        &mut reg,
        &mut table,
        j,
        Rights::JOB,
        &mut Quota::new(&mut jobs, kcore::job::Payer::unpoliced(JobId::ROOT)),
    )
    .unwrap();
    let o = table.get(h1).unwrap().obj;
    assert_eq!(
        jobs.heads().obj(j),
        Some(o),
        "the head names the job's object"
    );
    assert_eq!(reg.tracked().count(), 0, "no job object is tracked");
    // a second object of the job is refused, and takes nothing
    let live = reg.live_ids().len();
    jobs.retain(j);
    assert_eq!(
        ipc::job_object_create(
            &mut reg,
            &mut table,
            j,
            Rights::JOB,
            &mut Quota::new(&mut jobs, kcore::job::Payer::unpoliced(JobId::ROOT)),
        )
        .err(),
        Some(abi::status::Status::BadState),
        "a job has one object"
    );
    jobs.release(j);
    assert_eq!(reg.live_ids().len(), live);
    // a second handle names the one object
    let h2 = ipc::job_handle_to(&mut reg, &mut table, jobs.heads(), j, Rights::JOB).unwrap();
    assert_eq!(table.get(h2).unwrap().obj, o);
    // the signal follows the count, on the one object
    jobs.charge(j, Resource::Processes, 1).unwrap();
    ipc::sync_job_signals(&mut reg, &mut jobs, j);
    assert!(!quiet(&reg, o));
    jobs.credit(j, Resource::Processes, 1);
    ipc::sync_job_signals(&mut reg, &mut jobs, j);
    assert!(quiet(&reg, o));
    // the object goes with its last handle: the head names nothing, and a sync of the job is a no-op
    for h in [h1, h2] {
        table.close(&mut reg, h).unwrap();
    }
    for dead in reg.take_cleanups() {
        if let ipc::KObj::Job(dj) = dead {
            assert!(
                    ipc::job_object_gone(&mut reg, &mut jobs, &dj).is_none(),
                    "no exception channel in this world (JBO2: the end would be the destroyer's to close)"
                );
        }
    }
    assert!(!reg.is_alive(o));
    assert_eq!(jobs.heads().obj(j), None, "the head forgets the object");
    assert!(
        jobs.usage(j).is_none(),
        "and the job's record went with its last use"
    );
    assert_eq!(
        jobs.heads().direct(JobId::ROOT),
        0,
        "the root's count is back"
    );
}

#[test]
fn a_sync_looks_only_at_the_line_of_the_job_named() {
    let mut own_reg = kcore::ipc::KOwned::new();
    let mut reg = own_reg.cx();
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

/// LGS3 (the Fable review): a job that counted a process before its object was made (a host world's order; `Jobs::object_made`) shows the
/// object's flag in its head from the object's first moment, so the end of that process raises NO_PROCESSES: with the head left showing the
/// default (no processes) the last end's level was skipped and the flag stuck down.
#[test]
fn no_processes_rises_on_an_object_made_after_its_job_had_a_process() {
    let mut own_reg = kcore::ipc::KOwned::new();
    let mut reg = own_reg.cx();
    let mut table = HandleTable::new(100);
    let mut jobs = Jobs::new();
    let j = jobs.create(JobId::ROOT, Limits::UNLIMITED).unwrap();
    // a process first, synced with no object to show it on
    jobs.charge(j, Resource::Processes, 1).unwrap();
    ipc::sync_job_signals(&mut reg, &mut jobs, j);
    let o = job_object(&mut reg, &mut table, &mut jobs, j);
    assert!(!quiet(&reg, o), "the job has a process");
    assert!(
        !jobs.heads().np_shown(j),
        "the head shows what the object shows"
    );
    // the process ends: the level is not skipped
    jobs.credit(j, Resource::Processes, 1);
    ipc::sync_job_signals(&mut reg, &mut jobs, j);
    assert!(quiet(&reg, o), "the last process's end raises NO_PROCESSES");
}
