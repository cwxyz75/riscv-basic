//! `process_create` on the host (TS3c): the job it is charged to, every failure giving back what it took, the process it records.
use abi::rights::Rights;
use abi::status::Status;
use kcore::aspace::Vmos;
use kcore::frame::FrameDb;
use kcore::handle::HandleTable;
use kcore::ipc::{self, Quota};
use kcore::job::{JobId, Limits, Resource};
use kcore::pagetable::PageTable;
use kcore::Mm;
use ksys::{ProcState, UserState};

mod common;
use common::FakeMem;

struct W {
    us: UserState,
    jobs: kcore::job::Jobs,
    mm: Mm<FakeMem>,
    kernel: PageTable,
}

/// Process 1 is the creator; the "kernel" has one page table.
fn world(frames: usize) -> W {
    let mut mm = Mm {
        db: FrameDb::new(3000, frames),
        mem: FakeMem::default(),
    };
    let kernel = PageTable::new(&mut mm).unwrap();
    let mut us = UserState::new();
    let mut vmos = Vmos::new();
    let mut jobs = kcore::job::Jobs::new();
    let _ = &mut vmos;
    let first = ksys::process_create(&mut us, &mut mm, &mut jobs, &kernel, true, 0, 0, [0; 6]);
    // (no creator yet: process 0 does not exist)
    assert_eq!(first, Err(Status::BadState));
    // (the creator is process 1 and has its object, as every process does: its id is that object's koid, the first the registry issues)
    let mut creator = blank(&mut mm, &kernel, JobId::ROOT);
    let (_, obj, pid) = ipc::process_object_create_own_in(
        &mut us.objs,
        &mut creator.handles,
        false,
        &mut Quota {
            jobs: &mut jobs,
            job: Some(JobId::ROOT),
        },
    )
    .unwrap();
    assert_eq!(pid, 1);
    creator.obj = Some(obj);
    ksys::put_process(&mut us.procs, pid, creator);
    W {
        us,
        jobs,
        mm,
        kernel,
    }
}

fn blank(mm: &mut Mm<FakeMem>, kernel: &PageTable, job: JobId) -> ksys::Process {
    ksys::Process {
        live_tids: Default::default(),
        aspace: std::sync::Arc::new(klock::aslock::AsCell::new(
            1,
            kcore::aspace::AddressSpace::new(PageTable::new_with_kernel_half(mm, kernel).unwrap()),
        )),
        handles: kcore::fbox::FBox::try_new(HandleTable::new(64))
            .ok()
            .expect("a handle table"),
        tag: kcore::asid::AsTag { asid: 1, gen: 1 },
        vmos: Vec::new(),
        entry: 0,
        arg: 0,
        exit_code: None,
        kernel_end: None,
        exc_channel: None,
        start_sp: 0,
        obj: None,
        state: ProcState::Running,
        detached: false,
        killed: None,
        stopped: false,
        threads_alive: 0,
        job,
        stacks: Default::default(),
        stack_hint: 0,
        privileged: false,
        libsys: Default::default(),
    }
}

impl W {
    fn create(&mut self, ok: bool, a: [u64; 6]) -> Result<u64, Status> {
        ksys::process_create(
            &mut self.us,
            &mut self.mm,
            &mut self.jobs,
            &self.kernel,
            ok,
            1,
            abi::user::STACK_ARENA_BASE,
            a,
        )
    }
    fn used(&self, job: JobId, r: Resource) -> u64 {
        self.jobs.usage(job).unwrap().get(r)
    }
    fn job_handle(&mut self, job: JobId, rights: Rights) -> u64 {
        let p = self.us.procs.get_mut(&1).unwrap();

        ipc::job_object_create(
            &mut self.us.objs,
            &mut p.handles,
            job,
            rights,
            &mut Quota {
                jobs: &mut self.jobs,
                job: Some(JobId::ROOT),
            },
        )
        .unwrap()
        .0
    }
}

#[test]
fn a_process_is_made_in_the_created_state_and_charged() {
    let mut w = world(400);
    let (procs, pages, frames) = (
        w.used(JobId::ROOT, Resource::Processes),
        w.used(JobId::ROOT, Resource::Pages),
        w.jobs.kernel_frames(),
    );
    let h = w.create(true, [0; 6]).unwrap();
    let e = w.us.procs[&1].handles.get(abi::Handle(h)).unwrap();
    assert!(
        e.rights.contains(Rights::MANAGE) && e.rights.contains(Rights::KILL),
        "the creator holds the process's authority"
    );
    let pid = *w.us.procs.keys().max().unwrap();
    assert_ne!(pid, 1);
    let p = &w.us.procs[&pid];
    assert_eq!(
        (p.state, p.detached, p.exit_code, p.threads_alive, p.job),
        (ProcState::Created, true, None, 0, JobId::ROOT)
    );
    assert_eq!(
        p.aspace.held_ref().table_pages(),
        0,
        "a new process holds no table but its root, charged as one kernel frame"
    );
    assert_eq!(w.used(JobId::ROOT, Resource::Processes), procs + 1);
    assert_eq!(
        (w.used(JobId::ROOT, Resource::Pages), w.jobs.kernel_frames()),
        (pages, frames + 1),
        "the root table is a kernel frame, not a page (T254)"
    );
}

/// T294: the kernel's record of a process is charged to its job as kernel bytes, with the process, and given back with it (`PROCESS_RECORD_BYTES`,
/// beside the bytes of the process object and its root table's frame, T254); a job with too little kernel memory refuses the process and keeps
/// nothing of it.
#[test]
fn a_process_record_is_charged_as_kernel_bytes_and_a_short_job_refuses_it() {
    let mut w = world(400);
    let kb = w.used(JobId::ROOT, Resource::KernelBytes);
    w.create(true, [0; 6]).unwrap();
    assert_eq!(
        w.used(JobId::ROOT, Resource::KernelBytes) - kb,
        kcore::job::PROCESS_RECORD_BYTES + kcore::ipc::OBJECT_BYTES + 4096,
        "the record, the object body and the root table"
    );
    // room for the record and the root table, but not the object body as well
    let tiny = w
        .jobs
        .create(
            JobId::ROOT,
            Limits {
                kernel_bytes: kcore::job::PROCESS_RECORD_BYTES + 4096,
                ..Limits::UNLIMITED
            },
        )
        .unwrap();
    let th = w.job_handle(tiny, Rights::JOB);
    assert_eq!(w.create(true, [th, 0, 0, 0, 0, 0]), Err(Status::Quota));
    assert_eq!(
        (
            w.used(tiny, Resource::Processes),
            w.used(tiny, Resource::Pages),
            w.used(tiny, Resource::KernelBytes)
        ),
        (0, 0, 0),
        "a refusal keeps nothing"
    );
    // and the root table alone is refused too: room for the record and the body, a byte short of the frame
    w.jobs
        .set_limits(
            tiny,
            Limits {
                kernel_bytes: kcore::job::PROCESS_RECORD_BYTES + kcore::ipc::OBJECT_BYTES + 4095,
                ..Limits::UNLIMITED
            },
        )
        .unwrap();
    let frames = w.jobs.kernel_frames();
    assert_eq!(w.create(true, [th, 0, 0, 0, 0, 0]), Err(Status::Quota));
    assert_eq!(
        (w.used(tiny, Resource::KernelBytes), w.jobs.kernel_frames()),
        (0, frames)
    );
}

/// The koid of the object a handle of process 1 names (what `object_info` reports).
fn koid_of(w: &W, h: u64) -> u64 {
    let entry =
        w.us.procs
            .get(&1)
            .unwrap()
            .handles
            .get(abi::Handle(h))
            .unwrap();
    w.us.objs.koid(entry.obj).unwrap()
}

/// KERNEL-V1-SPEC 3.3, OD158 (5): the process id is the process object's koid: the key the process is held under is the koid `object_info` reports for
/// the creator's handle to it, and the process's record names that object.
#[test]
fn a_created_process_s_id_is_its_objects_koid() {
    let mut w = world(400);
    let mut seen = Vec::new();
    for _ in 0..3 {
        // (objects of other kinds between: the ids are koids, not a count of processes)
        w.job_handle(JobId::ROOT, Rights::JOB);
        let h = w.create(true, [0; 6]).unwrap();
        let koid = koid_of(&w, h);
        let p = w.us.procs.get(&1).unwrap();
        let (obj, pid, _, _) =
            ipc::process_of(&w.us.objs, &p.handles, abi::Handle(h), Rights::NONE).unwrap();
        assert_eq!(pid, koid, "the object names its process by its own koid");
        let rec =
            w.us.procs
                .get(&koid)
                .expect("the process is held under its koid");
        assert_eq!(rec.obj, Some(obj), "and its record names that object");
        assert!(!seen.contains(&koid), "no two processes share an id");
        seen.push(koid);
    }
    assert_eq!(w.us.procs.len(), 4, "the creator and three more");
}

/// CNT1: a process id is never issued twice and never wraps; it is a koid, so the refusal is the koid admission's. One koid before the end a creation
/// still succeeds and gets that koid; after it every creation is NO_MEMORY, leaving nothing charged and nothing held.
#[test]
fn creation_at_the_koid_end_is_refused_and_leaves_nothing() {
    let mut w = world(400);
    w.create(true, [0; 6]).unwrap();
    w.us.objs.fast_forward_koid(u64::MAX - 1);
    let h = w.create(true, [0; 6]).unwrap();
    assert_eq!(koid_of(&w, h), u64::MAX - 1, "the last koid but one");
    assert!(w.us.procs.contains_key(&(u64::MAX - 1)));
    let snapshot = |w: &W| {
        (
            w.us.procs.len(),
            w.used(JobId::ROOT, Resource::Processes),
            w.used(JobId::ROOT, Resource::KernelBytes),
            w.used(JobId::ROOT, Resource::Objects),
            w.jobs.kernel_frames(),
        )
    };
    let before = snapshot(&w);
    for _ in 0..2 {
        assert_eq!(w.create(true, [0; 6]), Err(Status::NoMemory));
    }
    assert_eq!(
        snapshot(&w),
        before,
        "the refused creations made no process and every charge was given back"
    );
    assert_eq!(
        w.us.objs.next_koid(),
        u64::MAX,
        "the counter did not move past the end"
    );
}

#[test]
fn the_job_handle_is_checked_and_the_new_process_is_charged_to_that_job() {
    let mut w = world(400);
    assert_eq!(
        w.create(true, [0x999, 0, 0, 0, 0, 0]),
        Err(Status::BadHandle)
    );
    let ev = w.us.procs.get_mut(&1).unwrap();
    let e = ipc::event_create_in(
        &mut w.us.objs,
        &mut ev.handles,
        &mut Quota {
            jobs: &mut w.jobs,
            job: Some(JobId::ROOT),
        },
    )
    .unwrap();
    assert_eq!(w.create(true, [e.0, 0, 0, 0, 0, 0]), Err(Status::WrongType));
    let weak = w.job_handle(JobId::ROOT, Rights::INSPECT);
    assert_eq!(
        w.create(true, [weak, 0, 0, 0, 0, 0]),
        Err(Status::AccessDenied),
        "MANAGE is needed"
    );
    let child = w.jobs.create(JobId::ROOT, Limits::UNLIMITED).unwrap();
    let ch = w.job_handle(child, Rights::JOB);
    w.create(true, [ch, 0, 0, 0, 0, 0]).unwrap();
    assert_eq!(
        (
            w.used(child, Resource::Processes),
            w.used(child, Resource::Pages),
            w.used(child, Resource::KernelBytes)
        ),
        (
            1,
            0,
            kcore::job::PROCESS_RECORD_BYTES + kcore::ipc::OBJECT_BYTES + 4096
        )
    );
}

#[test]
fn every_failure_gives_back_what_it_took() {
    let mut w = world(400);
    let snapshot = |w: &W| {
        (
            w.used(JobId::ROOT, Resource::Processes),
            w.used(JobId::ROOT, Resource::Pages),
            w.us.procs.len(),
            w.mm.db.free_count(),
        )
    };
    let before = snapshot(&w);
    // the kernel half no longer matches its snapshot, or too many processes exist
    assert_eq!(w.create(false, [0; 6]), Err(Status::NoMemory));
    // the job's process limit, then its page limit (the second charge: the first is given back)
    let procs = w
        .jobs
        .create(
            JobId::ROOT,
            Limits {
                processes: 0,
                ..Limits::UNLIMITED
            },
        )
        .unwrap();
    let ph = w.job_handle(procs, Rights::JOB);
    let before2 = snapshot(&w);
    assert_eq!(w.create(true, [ph, 0, 0, 0, 0, 0]), Err(Status::Quota));
    let pages = w
        .jobs
        .create(
            JobId::ROOT,
            Limits {
                pages: 0,
                ..Limits::UNLIMITED
            },
        )
        .unwrap();
    let pgh = w.job_handle(pages, Rights::JOB);
    assert_eq!(w.create(true, [pgh, 0, 0, 0, 0, 0]), Err(Status::Quota));
    assert_eq!(
        (
            w.used(procs, Resource::Processes),
            w.used(pages, Resource::Processes),
            w.used(pages, Resource::Pages)
        ),
        (0, 0, 0)
    );
    // no object may be charged to the creator's job: the page table is freed again, the charges given back
    let none = w
        .jobs
        .create(
            JobId::ROOT,
            Limits {
                objects: 0,
                ..Limits::UNLIMITED
            },
        )
        .unwrap();
    let nh = w.job_handle(none, Rights::JOB);
    assert_eq!(w.create(true, [nh, 0, 0, 0, 0, 0]), Err(Status::Quota));
    assert_eq!(
        (
            w.used(none, Resource::Processes),
            w.used(none, Resource::Pages)
        ),
        (0, 0)
    );
    assert_eq!(snapshot(&w).2, before2.2);
    assert_eq!(
        snapshot(&w).3,
        before2.3,
        "the page table made for the refused process went back"
    );
    let _ = before;
}

#[test]
fn a_machine_out_of_frames_refuses_with_no_memory_and_charges_nothing() {
    // a database too small to give a page table: the charge is given back
    let mut w = world(8);
    while w.mm.db.alloc().is_some() {}
    let before = (
        w.used(JobId::ROOT, Resource::Processes),
        w.used(JobId::ROOT, Resource::Pages),
    );
    assert_eq!(w.create(true, [0; 6]), Err(Status::NoMemory));
    assert_eq!(
        (
            w.used(JobId::ROOT, Resource::Processes),
            w.used(JobId::ROOT, Resource::Pages)
        ),
        before
    );
}
