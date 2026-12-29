//! Exception delivery on the host (EX2): a fault goes to the process's channel, then its job's and each ancestor's; the handler resolves it once
//! (retry, pass on, kill); a level whose channel is closed or absent is skipped; a process nobody handles for ends as it always did.
use abi::rights::Rights;
use abi::status::Status;
use abi::Handle;
use kcore::aspace::AddressSpace;
use kcore::frame::FrameDb;
use kcore::hview::Lookup;
use kcore::ipc::{self, ExcLevel, Quota};
use kcore::job::{JobId, Limits};
use kcore::pagetable::PageTable;
use kcore::Mm;
use ksys::exception::{self, Fault, Resolved, Target};
use ksys::{Process, UserState};

mod common;
use common::FakeMem;

fn process(mm: &mut Mm<FakeMem>, kernel: &PageTable, job: JobId, handles: usize) -> Process {
    ksys::Process::new(
        ksys::ProcParts {
            aspace: std::sync::Arc::new(klock::aslock::AsCell::new(
                1,
                AddressSpace::new(PageTable::new_with_kernel_half(mm, kernel).unwrap()),
            )),
            handles: kcore::fbox::FBox::try_new(klock::htcell::HtCell::standalone(0, handles))
                .expect("a handle table"),
            job,
            obj: None,
            detached: false,
            clock: 0,
        },
        ksys::ProcInner {
            ..Default::default()
        },
    )
    .started_with(
        kcore::asid::AsTag { asid: 1, gen: 1 },
        ksys::ProcState::Running,
    )
}

struct W {
    us: UserState,
    jobs: kcore::job::Jobs,
    /// a handle in process 1 (the handler) to process 2 (the one that faults), and to the root job and a child job
    ph: u64,
    root: u64,
    child: JobId,
    jh: u64,
}

fn world() -> W {
    world_with(64)
}

/// `world`, process 1 (the handler) allowed `handles` handles.
fn world_with(handles: usize) -> W {
    let mut mm = Mm {
        db: FrameDb::new(3000, 400),
        mem: FakeMem::default(),
    };
    let kernel = PageTable::new(&mut mm).unwrap();
    let mut us = UserState::new();
    let mut jobs = kcore::job::Jobs::new();
    // (the state's job heads are the ledger's, as the kernel shares them: delivery reads them with no lock, JBO1, JBO2)
    us.job_heads = jobs.heads_shared().clone();
    let child = jobs.create(JobId::ROOT, Limits::UNLIMITED).unwrap();
    ksys::put_process(
        &us.shared.procs,
        1,
        process(&mut mm, &kernel, JobId::ROOT, handles),
    );
    ksys::put_process(&us.shared.procs, 2, process(&mut mm, &kernel, child, 64));
    for (pid, job) in [(1, JobId::ROOT), (2, child)] {
        jobs.reserve_member(job).unwrap();
        jobs.add_member(job, pid);
    }
    us.add_thread(5, 2, None).unwrap();
    fn q(jobs: &mut kcore::job::Jobs) -> Quota<'_> {
        Quota::new(jobs, kcore::job::Payer::unpoliced(JobId::ROOT))
    }
    let p1 = us.shared.procs.get(&1).unwrap();
    let (ph, _) = ipc::process_object_create_in(
        &mut kcore::ipc::Kobjs::new(&us.shared.reg, &mut us.sec),
        p1.handles.held_mut(),
        2,
        false,
        &mut q(&mut jobs),
    )
    .unwrap();
    let root = ipc::job_object_create(
        &mut kcore::ipc::Kobjs::new(&us.shared.reg, &mut us.sec),
        p1.handles.held_mut(),
        JobId::ROOT,
        Rights::JOB,
        &mut q(&mut jobs),
    )
    .unwrap()
    .0;
    // (JBO1: the child job's object counts in its parent's `direct`, as `job_create`'s admission counts it)
    ipc::job_direct_up(
        &mut kcore::ipc::Kobjs::new(&us.shared.reg, &mut us.sec),
        jobs.heads(),
        JobId::ROOT,
    )
    .unwrap();
    let jh = ipc::job_object_create(
        &mut kcore::ipc::Kobjs::new(&us.shared.reg, &mut us.sec),
        p1.handles.held_mut(),
        child,
        Rights::JOB,
        &mut q(&mut jobs),
    )
    .unwrap()
    .0;
    // (process 2 counts in the child job, as `process_create`'s admission counts it: the job's object lives while the process does, JBO1)
    ipc::job_direct_up(&mut us.objs(), jobs.heads(), child).unwrap();
    jobs.charge(child, kcore::job::Resource::Processes, 1)
        .unwrap();
    jobs.retain(child);
    W {
        us,
        jobs,
        ph: ph.0,
        root,
        child,
        jh,
    }
}

const FAULT: Fault = Fault {
    kind: 2, // ILLEGAL
    pc: 0x40_0000,
    address: 0,
    cause: 2,
};

impl W {
    fn read(&mut self, ch: u64) -> (Vec<u8>, Vec<Handle>) {
        let p1 = self.us.shared.procs.get(&1).unwrap();
        let r = ipc::channel_read_in(
            &mut kcore::ipc::Kobjs::new(&self.us.shared.reg, &mut self.us.sec),
            p1.handles.held_mut(),
            Handle(ch),
            64,
            4,
            &mut self.jobs,
        )
        .unwrap();
        (r.data, r.handles)
    }
}

#[test]
fn a_fault_goes_to_the_process_channel_and_is_resolved_once() {
    let mut w = world();
    let ch =
        exception::exception_channel(&mut w.us, &mut w.jobs, 1, Target::Process(w.ph)).unwrap();
    assert!(exception::deliver(
        &mut w.us,
        &mut w.jobs,
        2,
        5,
        &FAULT,
        None
    ));
    exception::stop_thread(&w.us, 5);
    // (the thread parks as it returns to user mode)
    let _ = w.us.with_suspend(5, |s| s.return_to_user()).unwrap();
    let (data, handles) = w.read(ch);
    assert_eq!(data.len(), abi::exception::MESSAGE_BYTES);
    let words: Vec<u64> = data
        .chunks(8)
        .map(|c| u64::from_le_bytes(c.try_into().unwrap()))
        .collect();
    assert_eq!(
        words,
        vec![2, 5, 0x40_0000, 0, 2],
        "kind, tid, pc, address, cause"
    );
    assert_eq!(handles.len(), 2, "the thread and the exception");
    let eh = handles[1].0;
    assert_eq!(
        exception::exception_resume(&mut w.us, &mut w.jobs, 1, eh, 9),
        Err(Status::InvalidArgs)
    );
    assert_eq!(
        exception::exception_resume(&mut w.us, &mut w.jobs, 1, eh, abi::exception::RETRY),
        Ok(Resolved::Retry { tid: 5, wake: true })
    );
    assert_eq!(
        exception::exception_resume(&mut w.us, &mut w.jobs, 1, eh, abi::exception::RETRY),
        Err(Status::BadState),
        "an exception is resolved once"
    );
    assert!(
        w.us.with_thread(5, |t| t.suspend().is_none())
            .unwrap_or(true),
        "the thread is released"
    );
}

#[test]
fn next_reaches_the_job_then_the_ancestors_and_with_none_left_the_process_ends_as_it_always_did() {
    let mut w = world();
    let pch =
        exception::exception_channel(&mut w.us, &mut w.jobs, 1, Target::Process(w.ph)).unwrap();
    let jch = exception::exception_channel(&mut w.us, &mut w.jobs, 1, Target::Job(w.jh)).unwrap();
    let rch = exception::exception_channel(&mut w.us, &mut w.jobs, 1, Target::Job(w.root)).unwrap();
    assert!(exception::deliver(
        &mut w.us,
        &mut w.jobs,
        2,
        5,
        &FAULT,
        None
    ));
    exception::stop_thread(&w.us, 5);
    let (_, h) = w.read(pch);
    assert_eq!(
        exception::exception_resume(&mut w.us, &mut w.jobs, 1, h[1].0, abi::exception::NEXT),
        Ok(Resolved::Passed)
    );
    let (_, h) = w.read(jch);
    assert_eq!(
        exception::exception_resume(&mut w.us, &mut w.jobs, 1, h[1].0, abi::exception::NEXT),
        Ok(Resolved::Passed),
        "the job's channel passes it to the root's"
    );
    let (_, h) = w.read(rch);
    assert_eq!(
        exception::exception_resume(&mut w.us, &mut w.jobs, 1, h[1].0, abi::exception::NEXT),
        Ok(Resolved::Kill {
            pid: 2,
            code: -1002
        }),
        "no level left: the usual exit code"
    );
    let _ = w.child;
}

// T257, OD155 ("a failure to deliver for want of memory cannot happen"): a thread covered by two levels holds the room for two exceptions, so a
// NEXT reaches the second level while the handler of the first still holds its exception and the job can be charged nothing more
#[test]
fn next_reaches_the_next_level_while_the_job_is_at_its_object_limit() {
    let mut w = world();
    let pch =
        exception::exception_channel(&mut w.us, &mut w.jobs, 1, Target::Process(w.ph)).unwrap();
    let jch = exception::exception_channel(&mut w.us, &mut w.jobs, 1, Target::Job(w.jh)).unwrap();
    assert!(exception::deliver(
        &mut w.us,
        &mut w.jobs,
        2,
        5,
        &FAULT,
        None
    ));
    exception::stop_thread(&w.us, 5);
    let (_, h) = w.read(pch);
    // (the faulting job can be charged no other object or kernel byte: the refill at the NEXT is refused)
    let u = w.jobs.usage(w.child).unwrap();
    let mut l = w.jobs.limits(w.child).unwrap();
    l.objects = u.objects;
    l.kernel_bytes = u.kernel_bytes;
    w.jobs.set_limits(w.child, l).unwrap();
    assert_eq!(
        exception::exception_resume(&mut w.us, &mut w.jobs, 1, h[1].0, abi::exception::NEXT),
        Ok(Resolved::Passed),
        "the job's level takes it from the room made for it"
    );
    let (_, h2) = w.read(jch);
    assert_eq!(h2.len(), 2, "the job's channel got it");
    assert_eq!(
        exception::exception_resume(&mut w.us, &mut w.jobs, 1, h2[1].0, abi::exception::NEXT),
        Ok(Resolved::Kill {
            pid: 2,
            code: -1002
        }),
        "no level left"
    );
    let _ = h;
}

#[test]
fn a_level_that_cannot_take_it_is_skipped_and_with_no_channel_anywhere_nothing_is_delivered() {
    let mut w = world();
    // no channel: not delivered
    assert!(!exception::deliver(
        &mut w.us,
        &mut w.jobs,
        2,
        5,
        &FAULT,
        None
    ));
    // a process channel whose user end closed is skipped: the job's takes it
    let pch =
        exception::exception_channel(&mut w.us, &mut w.jobs, 1, Target::Process(w.ph)).unwrap();
    let jch = exception::exception_channel(&mut w.us, &mut w.jobs, 1, Target::Job(w.jh)).unwrap();
    {
        let p1 = w.us.shared.procs.get(&1).unwrap();
        p1.handles
            .held_mut()
            .close(
                &mut kcore::ipc::Kobjs::new(&w.us.shared.reg, &mut w.us.sec),
                Handle(pch),
            )
            .unwrap();
    }
    assert!(exception::deliver(
        &mut w.us,
        &mut w.jobs,
        2,
        5,
        &FAULT,
        None
    ));
    let (_, h) = w.read(jch);
    assert_eq!(h.len(), 2, "the job's channel got it");
    // nothing is left behind by the level that refused: the kernel's table has the channel ends and nothing else of the refused offer
    let before = w.us.shared.ktable.with_table(|t| t.objects().count());
    assert!(!exception::deliver(
        &mut w.us,
        &mut w.jobs,
        2,
        6,
        &FAULT,
        Some(ExcLevel::Job(JobId::ROOT))
    ));
    assert_eq!(
        w.us.shared.ktable.with_table(|t| t.objects().count()),
        before
    );
}

#[test]
fn a_second_channel_is_refused_while_the_first_is_open_and_replaces_it_once_it_is_closed() {
    let mut w = world();
    let ch =
        exception::exception_channel(&mut w.us, &mut w.jobs, 1, Target::Process(w.ph)).unwrap();
    assert_eq!(
        exception::exception_channel(&mut w.us, &mut w.jobs, 1, Target::Process(w.ph)),
        Err(Status::BadState)
    );
    w.us.shared
        .procs
        .get(&1)
        .unwrap()
        .handles
        .held_mut()
        .close(
            &mut kcore::ipc::Kobjs::new(&w.us.shared.reg, &mut w.us.sec),
            Handle(ch),
        )
        .unwrap();
    assert!(exception::exception_channel(&mut w.us, &mut w.jobs, 1, Target::Process(w.ph)).is_ok());
    // MANAGE is needed
    let weak = {
        let p1 = w.us.shared.procs.get(&1).unwrap();
        p1.handles
            .held_mut()
            .duplicate(
                &mut kcore::ipc::Kobjs::new(&w.us.shared.reg, &mut w.us.sec),
                Handle(w.ph),
                Rights::WAIT,
            )
            .unwrap()
    };
    assert_eq!(
        exception::exception_channel(&mut w.us, &mut w.jobs, 1, Target::Process(weak.0)),
        Err(Status::AccessDenied)
    );
}

#[test]
fn closing_the_last_exception_handle_is_next_and_a_dead_process_discards_its_exceptions() {
    let mut w = world();
    let pch =
        exception::exception_channel(&mut w.us, &mut w.jobs, 1, Target::Process(w.ph)).unwrap();
    let jch = exception::exception_channel(&mut w.us, &mut w.jobs, 1, Target::Job(w.jh)).unwrap();
    assert!(exception::deliver(
        &mut w.us,
        &mut w.jobs,
        2,
        5,
        &FAULT,
        None
    ));
    let (_, h) = w.read(pch);
    // (the kernel hands a dead exception object back to `exception_dropped`: here the object is taken out the way cleanup does it)
    let (_, e) = ipc::exception_of(
        &kcore::ipc::Kobjs::new(&w.us.shared.reg, &mut w.us.sec),
        &w.us.shared.procs[&1].handles,
        h[1],
        Rights::MANAGE,
    )
    .unwrap();
    assert_eq!(
        exception::exception_dropped(&mut w.us, &mut w.jobs, &e),
        Some(Resolved::Passed)
    );
    let (_, h2) = w.read(jch);
    assert_eq!(h2.len(), 2, "it went to the job");
    // a process that has ended: nothing to resolve
    w.us.shared.procs.get(&2).unwrap().aspace.set_killed(-9);
    assert_eq!(
        exception::exception_resume(&mut w.us, &mut w.jobs, 1, h2[1].0, abi::exception::RETRY),
        Err(Status::BadState)
    );
    assert_eq!(
        exception::exception_dropped(&mut w.us, &mut w.jobs, &e),
        None
    );
    assert_eq!(
        exception::exception_channel(&mut w.us, &mut w.jobs, 1, Target::Process(w.ph)),
        Err(Status::BadState),
        "an ended process takes no channel"
    );
}

/// JBO2 (Q-JOBEXC (b), OD316): a job's exception channel end is its one object's (`JobObj::exc`, under the object's `OBJ`), mirrored in the job's
/// head (bit 0 of `exc_state`, counted in `with_channel`): found through the job (and only that job), the same through a second handle to the object,
/// kept while the process keeps the object when every handle to it is closed, and taken out of the object by the reap and closed.
#[test]
fn a_job_s_exception_channel_end_is_in_its_object() {
    let mut w = world();
    let obj = w.jobs.heads().obj(w.child).expect("the job's object");
    let root_obj = w.jobs.heads().obj(JobId::ROOT).expect("the root's object");
    assert_eq!(ipc::job_exc(&w.us.shared.reg, obj), None);
    assert!(!w.jobs.heads().has_channel(w.child) && !w.jobs.heads().any_channel());
    let jch = exception::exception_channel(&mut w.us, &mut w.jobs, 1, Target::Job(w.jh)).unwrap();
    let end = ipc::job_exc(&w.us.shared.reg, obj).expect("the job's object keeps its end");
    assert!(
        w.us.shared.ktable.get(end).is_ok(),
        "a handle in the kernel's table"
    );
    assert!(w.jobs.heads().has_channel(w.child), "the head's bit is set");
    assert_eq!(w.jobs.heads().channel_count(), 1, "and counted");
    assert!(
        ipc::job_exc(&w.us.shared.reg, root_obj).is_none()
            && !w.jobs.heads().has_channel(JobId::ROOT),
        "another job has none"
    );
    assert_eq!(
        exception::job_channels_whole_table(&w.us, &mut w.jobs),
        vec![(w.child, end)]
    );
    // (a second handle to the job's one object (JBO1): the channel is the job's, so it is there, and a second channel is refused while the first is read)
    let p1 = w.us.shared.procs.get(&1).unwrap();
    let jh2 = ipc::job_handle_to(
        &mut kcore::ipc::Kobjs::new(&w.us.shared.reg, &mut w.us.sec),
        p1.handles.held_mut(),
        w.jobs.heads(),
        w.child,
        Rights::JOB,
    )
    .unwrap()
    .0;
    assert_eq!(
        exception::exception_channel(&mut w.us, &mut w.jobs, 1, Target::Job(jh2)),
        Err(Status::BadState)
    );
    // (every handle to the job goes: its process keeps its object, and so its channel)
    for h in [w.jh, jh2] {
        w.close(h);
    }
    w.cleanup();
    assert_eq!(ipc::job_exc(&w.us.shared.reg, obj), Some(end));
    w.close(jch);
    exception::reap_closed_job_channels(&mut w.us, &mut w.jobs);
    assert_eq!(
        ipc::job_exc(&w.us.shared.reg, obj),
        None,
        "the job's end went"
    );
    assert!(
        !w.jobs.heads().has_channel(w.child) && w.jobs.heads().channel_count() == 0,
        "the head's bit and count with it"
    );
    assert!(w.us.shared.ktable.get(end).is_err(), "and it is closed");
}

/// JBO2, ORG1: the reap finds a closed job channel when the registry's count of destroyed peers says some died (KSC4), looking at every job that has one,
/// and takes the end out of the job's object; an end replaced since its peer closed is not taken, through either path, and the take
/// itself compares the end (`ipc::job_take_exc`: a stale end leaves the object's alone).
#[test]
fn a_closed_job_channel_is_reaped_from_its_object() {
    let mut w = world();
    let obj = w.jobs.heads().obj(w.child).unwrap();
    for scan in [false, true] {
        // the log's path, then the scan's
        let jch =
            exception::exception_channel(&mut w.us, &mut w.jobs, 1, Target::Job(w.jh)).unwrap();
        let end = ipc::job_exc(&w.us.shared.reg, obj).unwrap();
        w.close(jch);
        assert_eq!(
            exception::closed_job_channels_scan(&w.us, &mut w.jobs),
            vec![w.child],
            "the scan finds it"
        );
        assert_ne!(
            w.us.objs()
                .shared()
                .dead_peers_pending(kcore::object::CLOSE_JOB_EXC),
            0,
            "the count says a peer died"
        );
        exception::reap_closed_job_channels(&mut w.us, &mut w.jobs);
        assert_eq!(
            ipc::job_exc(&w.us.shared.reg, obj),
            None,
            "scan {scan}: taken out"
        );
        assert!(
            w.us.shared.ktable.get(end).is_err(),
            "scan {scan}: and closed"
        );
        assert!(!w.jobs.heads().any_channel());
    }
    for scan in [false, true] {
        // a channel whose user end closed, replaced by a new one before the reap: the new end stays
        let old =
            exception::exception_channel(&mut w.us, &mut w.jobs, 1, Target::Job(w.jh)).unwrap();
        let old_end = ipc::job_exc(&w.us.shared.reg, obj).unwrap();
        w.close(old);
        let new =
            exception::exception_channel(&mut w.us, &mut w.jobs, 1, Target::Job(w.jh)).unwrap();
        let new_end = ipc::job_exc(&w.us.shared.reg, obj).unwrap();
        assert_ne!(new_end, old_end);
        assert!(
            w.us.shared.ktable.get(old_end).is_err(),
            "the replaced end was closed by the call"
        );
        let _ = scan;
        exception::reap_closed_job_channels(&mut w.us, &mut w.jobs);
        assert_eq!(
            ipc::job_exc(&w.us.shared.reg, obj),
            Some(new_end),
            "scan {scan}: the replacement stays"
        );
        // the take compares: the stale end takes nothing
        assert!(!ipc::job_take_exc(
            &w.us.shared.reg,
            w.jobs.heads(),
            obj,
            old_end
        ));
        // and so does the install: a set that expects the stale end is BAD_STATE and changes nothing
        assert_eq!(
            ipc::job_set_exc(&w.us.shared.reg, w.jobs.heads(), obj, (Some(old_end), None)),
            Err(Status::BadState)
        );
        assert_eq!(ipc::job_exc(&w.us.shared.reg, obj), Some(new_end));
        assert!(w.jobs.heads().has_channel(w.child));
        w.close(new);
        exception::reap_closed_job_channels(&mut w.us, &mut w.jobs);
        assert_eq!(ipc::job_exc(&w.us.shared.reg, obj), None);
    }
}

/// JBO2: a thread spawn in a process under two jobs with channels counts the levels that cover it from the job heads with no lock: no object's lock
/// (no slot take) and no ledger (`covered` and the count under it, `levels`, have no `JobsAt` to take).
#[test]
fn the_levels_of_a_spawn_take_no_job_object_and_no_ledger_lock() {
    let mut w = world();
    let _rch =
        exception::exception_channel(&mut w.us, &mut w.jobs, 1, Target::Job(w.root)).unwrap();
    let _jch = exception::exception_channel(&mut w.us, &mut w.jobs, 1, Target::Job(w.jh)).unwrap();
    let before = kcore::order::slot_takes();
    assert!(exception::covered(&w.us, 2));
    assert_eq!(
        kcore::order::slot_takes(),
        before,
        "the levels are read with no object's lock"
    );
    // (the counter is live: a read of the job's end under its object's lock counts one take)
    let obj = w.jobs.heads().obj(w.child).unwrap();
    let before = kcore::order::slot_takes();
    assert!(ipc::job_exc(&w.us.shared.reg, obj).is_some());
    assert_eq!(
        kcore::order::slot_takes(),
        before + 1,
        "a slot take is counted"
    );
}

#[test]
fn a_job_channel_whose_user_end_closed_is_reaped_so_nothing_is_left() {
    let mut w = world();
    let before = w.us.shared.ktable.with_table(|t| t.objects().count());
    let jch = exception::exception_channel(&mut w.us, &mut w.jobs, 1, Target::Job(w.jh)).unwrap();
    // (JBO2: the kernel's end is the job's object's)
    assert_eq!(
        exception::job_channels_whole_table(&w.us, &mut w.jobs).len(),
        1
    );
    // the user end is open: nothing to reap
    exception::reap_closed_job_channels(&mut w.us, &mut w.jobs);
    assert_eq!(
        exception::job_channels_whole_table(&w.us, &mut w.jobs).len(),
        1
    );
    w.us.shared
        .procs
        .get(&1)
        .unwrap()
        .handles
        .held_mut()
        .close(
            &mut kcore::ipc::Kobjs::new(&w.us.shared.reg, &mut w.us.sec),
            Handle(jch),
        )
        .unwrap();
    exception::reap_closed_job_channels(&mut w.us, &mut w.jobs);
    assert!(!w.jobs.heads().any_channel(), "the job's end goes");
    // (thread 5 of the job's process holds the room for its exceptions, with the kernel's handle to its object, until it ends: T257)
    assert_eq!(
        w.us.shared.ktable.with_table(|t| t.objects().count()),
        before + 1,
        "and the kernel's end with it"
    );
    w.us.unregister_thread(5, &mut w.jobs);
    assert_eq!(
        w.us.shared.ktable.with_table(|t| t.objects().count()),
        before,
        "the thread's room goes with the thread"
    );
}

#[test]
fn the_thread_handle_in_a_message_takes_its_own_reference_and_closing_it_leaves_the_spawners() {
    let mut w = world();
    let ch =
        exception::exception_channel(&mut w.us, &mut w.jobs, 1, Target::Process(w.ph)).unwrap();
    // thread 5 of process 2 has an object and a handle of its own in process 2's table (what `thread_spawn` made)
    let (own, tobj) = {
        let p2 = w.us.shared.procs.get(&2).unwrap();
        let mut q = Quota::new(&mut w.jobs, kcore::job::Payer::unpoliced(JobId::ROOT));
        ipc::thread_object_create_in(
            &mut kcore::ipc::Kobjs::new(&w.us.shared.reg, &mut w.us.sec),
            p2.handles.held_mut(),
            2,
            &mut q,
        )
        .unwrap()
    };
    w.us.add_thread(5, 2, Some(tobj)).unwrap();
    assert!(exception::deliver(
        &mut w.us,
        &mut w.jobs,
        2,
        5,
        &FAULT,
        None
    ));
    let (_, h) = w.read(ch);
    // the handler closes its copy of the thread: the spawner's handle and object are still there
    w.us.shared
        .procs
        .get(&1)
        .unwrap()
        .handles
        .held_mut()
        .close(
            &mut kcore::ipc::Kobjs::new(&w.us.shared.reg, &mut w.us.sec),
            h[0],
        )
        .unwrap();
    assert!(
        ipc::thread_of(
            &kcore::ipc::Kobjs::new(&w.us.shared.reg, &mut w.us.sec),
            &w.us.shared.procs[&2].handles,
            own,
            Rights::NONE
        )
        .is_ok(),
        "the thread's own handle still names a live object"
    );
    // a second fault of the thread (after the handler resolved the first) reaches the handler with a live thread handle too
    exception::stop_thread(&w.us, 5);
    assert!(matches!(
        exception::exception_resume(&mut w.us, &mut w.jobs, 1, h[1].0, abi::exception::RETRY),
        Ok(Resolved::Retry { .. })
    ));
    assert!(exception::deliver(
        &mut w.us,
        &mut w.jobs,
        2,
        5,
        &FAULT,
        None
    ));
    let (_, h2) = w.read(ch);
    assert!(ipc::thread_of(
        &kcore::ipc::Kobjs::new(&w.us.shared.reg, &mut w.us.sec),
        &w.us.shared.procs[&1].handles,
        h2[0],
        Rights::MANAGE
    )
    .is_ok());
}

#[test]
fn a_level_whose_queue_is_full_is_skipped_and_the_exception_is_not_delivered_twice() {
    let mut w = world();
    let _pch =
        exception::exception_channel(&mut w.us, &mut w.jobs, 1, Target::Process(w.ph)).unwrap();
    // fill the process channel (nobody reads it): with no other level, a full queue means "not delivered"
    let mut tid = 100;
    w.us.add_thread(tid, 2, None).unwrap();
    while exception::deliver(&mut w.us, &mut w.jobs, 2, tid, &FAULT, None) {
        tid += 1;
        w.us.add_thread(tid, 2, None).unwrap();
        assert!(tid < 1000, "the queue never filled");
    }
    // a job channel now: the next fault goes there, once
    w.us.add_thread(7, 2, None).unwrap();
    let jch = exception::exception_channel(&mut w.us, &mut w.jobs, 1, Target::Job(w.jh)).unwrap();
    assert!(exception::deliver(
        &mut w.us,
        &mut w.jobs,
        2,
        7,
        &FAULT,
        None
    ));
    // the objects the refused offer left dead are resolved: cleaning them up passes nothing on
    for obj in w.us.objs().take_cleanups() {
        if let ipc::KObj::Exception(e) = obj {
            assert!(
                exception::exception_dropped(&mut w.us, &mut w.jobs, &e).is_none(),
                "a refused offer is not a decision"
            );
        }
    }
    assert_eq!(
        w.read_count(jch),
        1,
        "the job's channel holds one message for the one fault"
    );
}

#[test]
fn thread_resume_does_not_release_a_thread_stopped_for_an_exception() {
    let mut w = world();
    let ch =
        exception::exception_channel(&mut w.us, &mut w.jobs, 1, Target::Process(w.ph)).unwrap();
    assert!(exception::deliver(
        &mut w.us,
        &mut w.jobs,
        2,
        5,
        &FAULT,
        None
    ));
    exception::stop_thread(&w.us, 5);
    let _ = w.us.with_suspend(5, |s| s.return_to_user()).unwrap();
    let (_, h) = w.read(ch);
    // `thread_resume` from the handler: the thread is not suspended (BAD_STATE) and stays stopped
    assert_eq!(
        ksys::thread_resume(&mut w.us, 1, 7, h[0].0, 0),
        Err(Status::BadState)
    );
    assert!(ksys::thread_is_suspended(&w.us, 5));
    // a `thread_suspend` on top, then RETRY: still stopped until the suspend is resumed
    ksys::thread_suspend(&mut w.us, 1, 7, h[0].0, 0).unwrap();
    assert_eq!(
        exception::exception_resume(&mut w.us, &mut w.jobs, 1, h[1].0, abi::exception::RETRY),
        Ok(Resolved::Retry {
            tid: 5,
            wake: false
        }),
        "stopped by the suspend still"
    );
    assert_eq!(
        ksys::thread_resume(&mut w.us, 1, 7, h[0].0, 0),
        Ok((5, true))
    );
    // an exception that is not the one the thread is stopped for does nothing: a later fault, then the old (resolved) one's drop
    assert!(exception::deliver(
        &mut w.us,
        &mut w.jobs,
        2,
        5,
        &FAULT,
        None
    ));
    exception::stop_thread(&w.us, 5);
    let (_, e) = ipc::exception_of(
        &kcore::ipc::Kobjs::new(&w.us.shared.reg, &mut w.us.sec),
        &w.us.shared.procs[&1].handles,
        h[1],
        Rights::MANAGE,
    )
    .unwrap();
    assert_eq!(
        exception::exception_dropped(&mut w.us, &mut w.jobs, &e),
        None,
        "the old one is resolved"
    );
}

impl W {
    /// How many messages wait on the user end `ch` (read and counted).
    fn read_count(&mut self, ch: u64) -> usize {
        let mut n = 0;
        loop {
            let p1 = self.us.shared.procs.get(&1).unwrap();
            match ipc::channel_read_in(
                &mut kcore::ipc::Kobjs::new(&self.us.shared.reg, &mut self.us.sec),
                p1.handles.held_mut(),
                Handle(ch),
                64,
                4,
                &mut self.jobs,
            ) {
                Ok(r) => {
                    n += 1;
                    for h in r.handles {
                        let p1 = self.us.shared.procs.get(&1).unwrap();
                        let _ = p1.handles.held_mut().close(
                            &mut kcore::ipc::Kobjs::new(&self.us.shared.reg, &mut self.us.sec),
                            h,
                        );
                    }
                }
                Err(_) => return n,
            }
        }
    }
}

/// AC4: an exception channel is a channel of the job of the object it belongs to, and that job's creation policy may forbid channels:
/// ACCESS_DENIED, with nothing charged (no exception room, no channel) and nothing left to undo.
#[test]
fn a_job_that_denies_channels_refuses_an_exception_channel_and_charges_nothing() {
    let mut w = world();
    let mut l = w.jobs.limits(w.child).unwrap();
    l.deny = abi::deny::CHANNEL;
    w.jobs.set_limits(w.child, l).unwrap();
    let before = (
        w.jobs.usage(w.child).unwrap(),
        w.jobs.usage(JobId::ROOT).unwrap(),
        w.us.reg.live(),
        w.us.procs[&1].handles.held_mut().len(),
    );
    for target in [Target::Process(w.ph), Target::Job(w.jh)] {
        assert_eq!(
            exception::exception_channel(&mut w.us, &mut w.jobs, 1, target),
            Err(abi::status::Status::AccessDenied)
        );
    }
    assert_eq!(
        (
            w.jobs.usage(w.child).unwrap(),
            w.jobs.usage(JobId::ROOT).unwrap(),
            w.us.reg.live(),
            w.us.procs[&1].handles.held_mut().len(),
        ),
        before,
        "nothing was charged or made"
    );
    // a job that allows channels is served
    l.deny = 0;
    assert!(
        w.jobs.set_limits(w.child, l).is_err(),
        "the mask only grows"
    );
}

/// T335 F: the sweep walks the processes' handle tables by a cursor on the process id, with no list of them (so it allocates nothing and has no size limit): it
/// passes every process in id order, skips one that goes while it runs, and ends.
#[test]
fn a_sweep_walks_the_processes_by_a_cursor_and_survives_one_that_goes() {
    let mut w = world();
    let ended = |us: &mut UserState, drop_two: bool| {
        let mut col = kcore::collect::Collector::new();
        assert!(us.sweep_start(&mut col), "a sweep starts");
        assert_eq!(col.sweep.root_next, 0);
        let mut seen_past_one = false;
        for _ in 0..10_000 {
            let _ = us.sweep_slice(&mut col, 2);
            if col.sweep.root_next > 1 {
                seen_past_one = true;
                if drop_two {
                    us.procs.remove(&2);
                }
            }
            if !us.reg.sweep_active() {
                return seen_past_one;
            }
        }
        panic!("the sweep does not end");
    };
    assert!(ended(&mut w.us, false), "the cursor passed process 1");
    assert!(ended(&mut w.us, true), "a sweep that loses process 2 ends");
}

/// T335 F (review): the slot offset of a part-scanned table belongs to its process. When process 1, scanned part-way, goes between two slices, process 2's table
/// is scanned from its first slot, not from process 1's offset (a root skipped there is an object freed while reachable).
#[test]
fn a_part_scanned_process_that_goes_does_not_move_the_next_ones_start() {
    let mut w = world();
    let us = &mut w.us;
    let jobs = &mut w.jobs;
    for _ in 0..3 {
        let p2 = us.shared.procs.get(&2).unwrap();
        ipc::process_object_create_in(
            &mut kcore::ipc::Kobjs::new(&us.shared.reg, &mut us.sec),
            p2.handles.held_mut(),
            2,
            false,
            &mut Quota::new(jobs, kcore::job::Payer::unpoliced(JobId::ROOT)),
        )
        .unwrap();
    }
    let n1 = us.procs[&1].handles.held_ref().slot_count();
    let n2 = us.procs[&2].handles.held_ref().slot_count();
    assert!(
        n1 >= 2 && n2 >= 3,
        "the tables are big enough to span slices ({n1}, {n2})"
    );
    let mut col = kcore::collect::Collector::new();
    assert!(us.sweep_start(&mut col));
    let _ = us.sweep_slice(&mut col, 1); // (process 1, its first slot)
    assert_eq!((col.sweep.root_next, col.sweep.root_slot), (1, 1));
    us.procs.remove(&1);
    let _ = us.sweep_slice(&mut col, 1); // (process 2 from its first slot)
    assert_eq!(
        (col.sweep.root_next, col.sweep.root_slot),
        (2, 1),
        "process 2 starts at slot 0"
    );
}

/// KSC4, ORG1: the job exception channels whose user end closed are found when the registry's count of destroyed peers says some died, not by a look at every
/// job's at every call: after every step of a random run of giving jobs channels, closing their user ends, replacing a channel and reaping, a closed channel
/// the scan finds is a death the count has not given up yet.
#[test]
fn the_count_of_dead_job_channels_misses_none_after_random_operations() {
    let mut w = world();
    fn q(jobs: &mut kcore::job::Jobs) -> Quota<'_> {
        Quota::new(jobs, kcore::job::Payer::unpoliced(JobId::ROOT))
    }
    // (jobs with a handle each, in process 1; each may have a channel whose user end is `chans[i]`)
    let mut jobs_h: Vec<u64> = Vec::new();
    let mut chans: Vec<Option<u64>> = Vec::new();
    let mut seed = 0x1234_5678_9ABC_DEF1_u64;
    let mut reaped = 0;
    for step in 0..600 {
        seed = seed
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        let pick = (seed >> 40) as usize;
        match (seed >> 33) % 5 {
            0 if jobs_h.len() < 12 => {
                let j = w.jobs.create(JobId::ROOT, Limits::UNLIMITED).unwrap();
                ipc::job_direct_up(
                    &mut kcore::ipc::Kobjs::new(&w.us.shared.reg, &mut w.us.sec),
                    w.jobs.heads(),
                    JobId::ROOT,
                )
                .unwrap();
                let p1 = w.us.shared.procs.get(&1).unwrap();
                let h = ipc::job_object_create(
                    &mut kcore::ipc::Kobjs::new(&w.us.shared.reg, &mut w.us.sec),
                    p1.handles.held_mut(),
                    j,
                    Rights::JOB,
                    &mut q(&mut w.jobs),
                )
                .unwrap()
                .0;
                jobs_h.push(h);
                chans.push(None);
            }
            1 if !jobs_h.is_empty() => {
                // a channel for a job (or a new one over a closed one)
                let i = pick % jobs_h.len();
                if let Ok(c) =
                    exception::exception_channel(&mut w.us, &mut w.jobs, 1, Target::Job(jobs_h[i]))
                {
                    chans[i] = Some(c);
                }
            }
            2 | 3 if !jobs_h.is_empty() => {
                let i = pick % jobs_h.len();
                if let Some(c) = chans[i].take() {
                    w.us.shared
                        .procs
                        .get(&1)
                        .unwrap()
                        .handles
                        .held_mut()
                        .close(
                            &mut kcore::ipc::Kobjs::new(&w.us.shared.reg, &mut w.us.sec),
                            Handle(c),
                        )
                        .unwrap();
                }
            }
            _ => {
                let want = exception::closed_job_channels_scan(&w.us, &mut w.jobs);
                reaped += want.len();
                exception::reap_closed_job_channels(&mut w.us, &mut w.jobs);
                assert!(
                    exception::closed_job_channels_scan(&w.us, &mut w.jobs).is_empty(),
                    "step {step}: every dead channel was reaped"
                );
            }
        }
        if !exception::closed_job_channels_scan(&w.us, &mut w.jobs).is_empty() {
            assert_ne!(
                w.us.objs()
                    .shared()
                    .dead_peers_pending(kcore::object::CLOSE_JOB_EXC),
                0,
                "step {step}: a dead channel and the count says nothing"
            );
        }
    }
    assert!(reaped > 3, "the run reaped some channels ({reaped})");
}

impl W {
    /// Process 1 closes `h`.
    fn close(&mut self, h: u64) {
        self.us
            .shared
            .procs
            .get(&1)
            .unwrap()
            .handles
            .held_mut()
            .close(
                &mut kcore::ipc::Kobjs::new(&self.us.shared.reg, &mut self.us.sec),
                Handle(h),
            )
            .unwrap();
    }

    /// The objects destroyed, cleaned up as the kernel's `bury` does, and the deferred credits settled.
    fn cleanup(&mut self) {
        for _ in 0..3 {
            for dead in self.us.objs().take_cleanups() {
                if let ipc::KObj::Job(j) = dead {
                    ksys::job_object_destroyed(&mut self.us, &mut self.jobs, &j);
                }
            }
        }
        while !self.us.objs().release_step(kcore::object::RELEASE_UNITS) {}
    }

    /// Process 2 ends, as the kernel's teardown ends it: its thread goes, then its count in its job (`ksys::process_left_job`), then the cleanup.
    fn process_2_ends(&mut self) {
        self.us.unregister_thread(5, &mut self.jobs);
        let p = self.us.procs.remove(&2).unwrap();
        self.jobs.remove_member(p.job, 2);
        ksys::process_left_job(&mut self.us.objs(), &mut self.jobs, p.job, |_| {});
        self.cleanup();
    }
}

/// JBO2 (Q-JOBEXC (b)): a job's exception channel lives as long as the job's object, which its processes hold: with every handle to J closed, a fault of
/// J's process still reaches J's channel; when the process ends, the object goes and the channel's kernel end with it, so the handler's end reads
/// PEER_CLOSED, and once the handler closes it the channel's charge is back and J's record goes.
#[test]
fn a_job_channel_outlives_the_job_handles() {
    let mut w = world();
    let jch = exception::exception_channel(&mut w.us, &mut w.jobs, 1, Target::Job(w.jh)).unwrap();
    let obj = w.jobs.heads().obj(w.child).expect("the job's object");
    w.close(w.jh);
    w.cleanup();
    assert!(w.us.reg.is_alive(obj), "the process keeps J's object");
    assert!(exception::deliver(
        &mut w.us,
        &mut w.jobs,
        2,
        5,
        &FAULT,
        None
    ));
    exception::stop_thread(&w.us, 5);
    let (data, h) = w.read(jch);
    assert_eq!(
        data.len(),
        abi::exception::MESSAGE_BYTES,
        "the fault reached J's channel"
    );
    assert!(matches!(
        exception::exception_resume(&mut w.us, &mut w.jobs, 1, h[1].0, abi::exception::RETRY),
        Ok(Resolved::Retry { tid: 5, .. })
    ));
    for x in h {
        w.close(x.0);
    }
    w.process_2_ends();
    assert!(
        !kcore::ipc::Kobjs::new(&w.us.shared.reg, &mut w.us.sec).is_alive(obj),
        "J's object goes with its process"
    );
    let p1 = w.us.shared.procs.get(&1).unwrap();
    assert_eq!(
        ipc::channel_read_in(
            &mut kcore::ipc::Kobjs::new(&w.us.shared.reg, &mut w.us.sec),
            p1.handles.held_mut(),
            Handle(jch),
            64,
            4,
            &mut w.jobs,
        )
        .err(),
        Some(ipc::ReadError::Status(Status::PeerClosed)),
        "the kernel's end went with the object"
    );
    assert!(
        w.jobs.usage(w.child).is_some(),
        "the channel's charge holds J's record"
    );
    w.close(jch);
    w.cleanup();
    assert!(
        w.jobs.usage(w.child).is_none(),
        "the channel's charge is back and J's record goes"
    );
}

/// Two rooms can be made for one thread before either is installed (a new channel's cover beside the thread's own delivery), each with a thread object
/// promised. The thread has one object all the same: the second install's object is nobody's, its handle is closed, and the room that stays (the
/// deeper one) gets a handle to the object the thread has.
#[test]
fn a_second_room_installed_with_an_object_of_its_own_gets_its_handle_to_the_thread_s_one() {
    let mut w = world();
    let first = exception::room_make(&mut w.us, &mut w.jobs, 2, true).unwrap();
    let pch =
        exception::exception_channel(&mut w.us, &mut w.jobs, 1, Target::Process(w.ph)).unwrap();
    let _jch = exception::exception_channel(&mut w.us, &mut w.jobs, 1, Target::Job(w.jh)).unwrap();
    // (made with two channels above the process: deeper than the first)
    let second = exception::room_make(&mut w.us, &mut w.jobs, 2, true).unwrap();
    w.us.add_thread(6, 2, None).unwrap();
    assert!(exception::room_install(&mut w.us, 6, first, None).is_none());
    let obj = w.us.shared.with_thread(6, |t| t.obj).flatten().unwrap();
    let live = w.us.shared.reg.live();
    let back =
        exception::room_install(&mut w.us, 6, second, None).expect("the shallower room comes back");
    exception::room_release(
        &mut kcore::ipc::Kobjs::new(&w.us.shared.reg, &mut w.us.sec),
        &w.us.shared.ktable,
        &mut w.jobs,
        back,
    );
    assert_eq!(w.us.shared.with_thread(6, |t| t.obj).flatten(), Some(obj));
    assert_eq!(
        w.us.shared.reg.live(),
        live,
        "the second object is gone, with its handle"
    );
    // and the message's thread handle names the thread's one object
    assert!(exception::deliver(
        &mut w.us,
        &mut w.jobs,
        2,
        6,
        &FAULT,
        None
    ));
    let (_, h) = w.read(pch);
    let named = w.us.shared.procs[&1].handles.held_mut().get(h[0]).unwrap();
    assert_eq!(named.obj, obj);
}

/// FP4, the end of a thread: it is marked leaving, under its lock, before the lock-free return's copies are cleared and before its records are taken, so
/// a debugger's write or read that takes the lock from then on finds it gone (and makes no record, charge or published copy).
#[test]
fn a_thread_that_is_leaving_takes_no_register_write_from_before_its_copies_are_cleared() {
    let w = world();
    exception::stop_thread(&w.us, 5);
    let _ = w.us.shared.with_suspend(5, |s| s.return_to_user()).unwrap();
    let may = |part: &ksys::UserPart| {
        let t = part.lock();
        (t.registers_writable(), t.registers_readable())
    };
    let mut steps = 0;
    let found = w.us.shared.parts.with(5, &mut |part| {
        assert_eq!(may(part), (true, true), "stopped and parked");
        let mut cleared = false;
        part.leave_registers(
            || {
                assert_eq!(may(part), (false, false), "before the copies are cleared");
                cleared = true;
            },
            |part| {
                assert_eq!(may(part), (false, false), "while the records are taken");
                steps += 1;
            },
        );
        assert!(cleared);
    });
    assert!(found);
    assert_eq!(steps, 1);
}

#[test]
fn a_second_job_install_while_one_runs_is_bad_state_and_a_refused_one_leaves_no_mark() {
    let mut w = world();
    let mut first = exception::install_begin(&mut w.us, &mut w.jobs, 1, Target::Job(w.jh)).unwrap();
    assert!(matches!(
        exception::install_begin(&mut w.us, &mut w.jobs, 1, Target::Job(w.jh)),
        Err(Status::BadState)
    ));
    exception::install_refuse(&mut w.us, &mut w.jobs, &mut first);
    // (while it is being undone the serial is still held)
    assert!(matches!(
        exception::install_begin(&mut w.us, &mut w.jobs, 1, Target::Job(w.jh)),
        Err(Status::BadState)
    ));
    while exception::uncover_step(&mut w.us, &mut w.jobs, &mut first) {}
    let ch = exception::exception_channel(&mut w.us, &mut w.jobs, 1, Target::Job(w.jh)).unwrap();
    assert!(ch != 0);
}

/// OLF4 (P25): a process channel's install whose target's threads come and go between its rounds still ends, with a room for every live thread: each
/// round serves what it listed, and what was built for a thread that has ended goes back.
#[test]
fn a_process_install_ends_while_the_targets_threads_come_and_go() {
    let mut w = world();
    for tid in [6, 7, 8] {
        w.us.add_thread(tid, 2, None).unwrap();
    }
    let mut install =
        exception::install_begin(&mut w.us, &mut w.jobs, 1, Target::Process(w.ph)).unwrap();
    // (the first round builds for the four)
    assert_eq!(
        exception::install_step(&mut w.us, &mut w.jobs, &mut install),
        Ok(true)
    );
    // (one ends and another starts: the count is what it was)
    w.us.unregister_thread(5, &mut w.jobs).unwrap();
    w.us.add_thread(9, 2, None).unwrap();
    let mut rounds = 0;
    while exception::install_step(&mut w.us, &mut w.jobs, &mut install).unwrap() {
        rounds += 1;
        assert!(rounds < 8, "the install does not end");
    }
    exception::install_commit(&mut w.us, &mut w.jobs, &mut install).unwrap();
    for tid in [6, 7, 8, 9] {
        assert_eq!(
            w.us.shared.with_thread(tid, |t| t.exc_room.is_some()),
            Some(true),
            "thread {tid} has a room"
        );
    }
}

/// OLF4: a job channel install that replaces a closed one is not refused because the reap took the closed end out while it ran.
#[test]
fn a_job_install_that_replaces_a_closed_channel_survives_the_reap() {
    let mut w = world();
    let old = exception::exception_channel(&mut w.us, &mut w.jobs, 1, Target::Job(w.jh)).unwrap();
    w.close(old);
    let mut install =
        exception::install_begin(&mut w.us, &mut w.jobs, 1, Target::Job(w.jh)).unwrap();
    exception::reap_closed_job_channels(&mut w.us, &mut w.jobs);
    while exception::install_step(&mut w.us, &mut w.jobs, &mut install).unwrap() {}
    exception::install_commit(&mut w.us, &mut w.jobs, &mut install).unwrap();
    assert!(w.jobs.heads().has_channel(w.child));
}

/// OLF4: a process's channel is stored by the install's last round, and that round says so (false): no step follows it at which a caller could give the
/// install up with the channel already in place.
#[test]
fn a_process_install_stores_its_channel_in_its_last_step() {
    let mut w = world();
    let mut install =
        exception::install_begin(&mut w.us, &mut w.jobs, 1, Target::Process(w.ph)).unwrap();
    loop {
        let more = exception::install_step(&mut w.us, &mut w.jobs, &mut install).unwrap();
        let stored = w.us.shared.procs.get(&2).unwrap().has_exc_channel();
        assert_eq!(
            stored, !more,
            "stored exactly by the step that says it is the last"
        );
        if !more {
            break;
        }
    }
    exception::install_commit(&mut w.us, &mut w.jobs, &mut install).unwrap();
}

/// KLIM10: a reap after one close costs the closes, not the jobs: 10,000 jobs each have an exception channel, the last job's user end closes, and the reap
/// takes that job's end out and looks at no other job's (a count of the object locks it takes: the old scan took one for every job with a channel).
#[test]
fn a_reap_after_one_close_looks_at_one_job_however_many_have_channels() {
    const N: usize = 10_000;
    fn q(jobs: &mut kcore::job::Jobs) -> Quota<'_> {
        Quota::new(jobs, kcore::job::Payer::unpoliced(JobId::ROOT))
    }
    let mut w = world_with(3 * N);
    // (the backstops of a small machine hold 16,384 objects and 2 MiB of queued messages: the job table is bounded by RAM, so the test has the room)
    w.us.shared.reg.set_object_cap(8 * N);
    let mut made: Vec<(JobId, u64)> = Vec::new();
    for _ in 0..N {
        let j = w.jobs.create(JobId::ROOT, Limits::UNLIMITED).unwrap();
        ipc::job_direct_up(
            &mut kcore::ipc::Kobjs::new(&w.us.shared.reg, &mut w.us.sec),
            w.jobs.heads(),
            JobId::ROOT,
        )
        .unwrap();
        let p1 = w.us.shared.procs.get(&1).unwrap();
        let h = ipc::job_object_create(
            &mut kcore::ipc::Kobjs::new(&w.us.shared.reg, &mut w.us.sec),
            p1.handles.held_mut(),
            j,
            Rights::JOB,
            &mut q(&mut w.jobs),
        )
        .unwrap()
        .0;
        let c = exception::exception_channel(&mut w.us, &mut w.jobs, 1, Target::Job(h)).unwrap();
        made.push((j, c));
    }
    assert_eq!(w.jobs.heads().channel_count(), N);
    // (nothing died: the reap looks at nothing)
    let before = kcore::order::slot_takes();
    exception::reap_closed_job_channels(&mut w.us, &mut w.jobs);
    assert_eq!(kcore::order::slot_takes(), before, "no death, no look");
    let (last, c) = *made.last().unwrap();
    w.close(c);
    let before = kcore::order::slot_takes();
    exception::reap_closed_job_channels(&mut w.us, &mut w.jobs);
    let takes = kcore::order::slot_takes() - before;
    assert!(
        takes < 100,
        "the reap of one close took {takes} object locks over {N} jobs with channels"
    );
    assert!(
        !w.jobs.heads().has_channel(last),
        "the closed job's end went"
    );
    assert_eq!(w.jobs.heads().channel_count(), N - 1, "and no other");
    // (the same for a close in the middle, and a second reap finds nothing)
    let (mid, c) = made[N / 2];
    w.close(c);
    exception::reap_closed_job_channels(&mut w.us, &mut w.jobs);
    assert!(!w.jobs.heads().has_channel(mid));
    assert_eq!(w.jobs.heads().channel_count(), N - 2);
    let before = kcore::order::slot_takes();
    exception::reap_closed_job_channels(&mut w.us, &mut w.jobs);
    assert_eq!(kcore::order::slot_takes(), before);
}

/// KLIM10: a close whose job goes before the reap loses none and keeps none. The job's user end closes (the job is pushed), the job's object is destroyed and
/// its record freed, its slot is made another job's, whose channel is open: the reap looks at the stale entry, finds the new job's end open, and leaves it.
/// (Mutation check: a reap that closes whatever end the entry's slot has takes the new job's channel and this test fails.)
#[test]
fn a_close_racing_the_jobs_destruction_loses_none_and_retains_none() {
    let mut w = world();
    fn q(jobs: &mut kcore::job::Jobs) -> Quota<'_> {
        Quota::new(jobs, kcore::job::Payer::unpoliced(JobId::ROOT))
    }
    fn make(w: &mut W, j: JobId) -> (u64, u64) {
        ipc::job_direct_up(
            &mut kcore::ipc::Kobjs::new(&w.us.shared.reg, &mut w.us.sec),
            w.jobs.heads(),
            JobId::ROOT,
        )
        .unwrap();
        let p1 = w.us.shared.procs.get(&1).unwrap();
        let h = ipc::job_object_create(
            &mut kcore::ipc::Kobjs::new(&w.us.shared.reg, &mut w.us.sec),
            p1.handles.held_mut(),
            j,
            Rights::JOB,
            &mut q(&mut w.jobs),
        )
        .unwrap()
        .0;
        let c = exception::exception_channel(&mut w.us, &mut w.jobs, 1, Target::Job(h)).unwrap();
        (h, c)
    }
    let old = w.jobs.create(JobId::ROOT, Limits::UNLIMITED).unwrap();
    let (h, c) = make(&mut w, old);
    w.close(c); // (the close: the job is pushed)
    assert!(w.jobs.heads().closed_pending());
    // (the job's last handle goes: its object, and the end it holds, are destroyed; its record is freed and its slot waits for the unlink)
    w.close(h);
    w.cleanup();
    assert!(
        !w.jobs.heads().has_channel(old),
        "the job and its channel are gone"
    );
    // (the slot goes to a new job: made, with a channel whose user end is open)
    while w.jobs.unlink_pending(16) > 0 {}
    let mut spare = Vec::new();
    let new = loop {
        let j = w.jobs.create(JobId::ROOT, Limits::UNLIMITED).unwrap();
        if j.index() == old.index() {
            break j;
        }
        spare.push(j);
        assert!(spare.len() < 8, "the freed slot is reused");
    };
    let (_h2, c2) = make(&mut w, new);
    assert!(w.jobs.heads().has_channel(new));
    exception::reap_closed_job_channels(&mut w.us, &mut w.jobs);
    assert!(
        w.jobs.heads().has_channel(new),
        "the new job's open channel is not taken for the old job's close"
    );
    assert_eq!(w.jobs.heads().channel_count(), 1);
    assert!(!w.jobs.heads().closed_pending(), "the stale entry is spent");
    // (and its own close is reaped as ever)
    w.close(c2);
    exception::reap_closed_job_channels(&mut w.us, &mut w.jobs);
    assert!(!w.jobs.heads().has_channel(new));
    assert_eq!(w.jobs.heads().channel_count(), 0);
}

/// KLIM10 (the Fable review): the user end closes between an install's begin, which hands it out, and its commit, which stores the kernel end in the job: the
/// close named the job and a reap spent that entry while the end was not the job's, so the commit looks at the end itself and takes it. Nothing is left that
/// no later close would name.
#[test]
fn a_user_end_closed_during_the_install_is_reaped_by_the_commit() {
    let mut w = world();
    let mut install =
        exception::install_begin(&mut w.us, &mut w.jobs, 1, Target::Job(w.jh)).unwrap();
    while exception::install_step(&mut w.us, &mut w.jobs, &mut install).unwrap() {}
    w.close(install.handle());
    // (the close's entry is looked at and spent: the job has no channel yet)
    exception::reap_closed_job_channels(&mut w.us, &mut w.jobs);
    assert!(!w.jobs.heads().has_channel(w.child));
    exception::install_commit(&mut w.us, &mut w.jobs, &mut install).unwrap();
    let obj = w.jobs.heads().obj(w.child).unwrap();
    assert_eq!(
        ipc::job_exc(&w.us.shared.reg, obj),
        None,
        "the dead end is not kept"
    );
    assert!(!w.jobs.heads().has_channel(w.child));
    assert_eq!(w.jobs.heads().channel_count(), 0);
    // (and the job takes a channel again)
    let c = exception::exception_channel(&mut w.us, &mut w.jobs, 1, Target::Job(w.jh)).unwrap();
    assert!(w.jobs.heads().has_channel(w.child));
    w.close(c);
    exception::reap_closed_job_channels(&mut w.us, &mut w.jobs);
    assert!(!w.jobs.heads().has_channel(w.child));
}
