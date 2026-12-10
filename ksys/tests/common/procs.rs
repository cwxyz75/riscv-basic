//! A world of processes (`ksys::UserState`) for the tests that create them: process 1 is the creator, in the root job, with its object; the
//! "kernel" has one page table.
use super::FakeMem;
use abi::status::Status;
use kcore::aspace::Vmos;
use kcore::frame::FrameDb;
use kcore::ipc::{self, Quota};
use kcore::job::JobId;
use kcore::pagetable::PageTable;
use kcore::Mm;
use ksys::{ProcState, UserState};

pub struct ProcWorld {
    pub us: UserState,
    pub jobs: kcore::job::Jobs,
    pub mm: Mm<FakeMem>,
    pub kernel: PageTable,
}

/// Process 1 is the creator; the "kernel" has one page table.
pub fn world(frames: usize) -> ProcWorld {
    let mut mm = Mm {
        db: FrameDb::new(3000, frames),
        mem: FakeMem::default(),
    };
    let kernel = PageTable::new(&mut mm).unwrap();
    let mut us = UserState::new();
    let mut vmos = Vmos::new();
    let mut jobs = kcore::job::Jobs::new();
    // (the state's job heads are the ledger's, as the kernel's first `Roots::make` shares them: the sweep's roots, JBO1)
    us.job_heads = jobs.heads_shared().clone();
    let _ = &mut vmos;
    let first = ksys::process_create(&mut us, &mut mm, &mut jobs, &kernel, true, 0, 0, [0; 6]);
    // (no creator yet: process 0 does not exist)
    assert_eq!(first, Err(Status::BadState));
    // (the creator is process 1 and has its object, as every process does: its id is that object's koid, the first the registry issues)
    let mut creator = blank(&mut mm, &kernel, JobId::ROOT);
    let (_, obj, pid) = ipc::process_object_create_own_in(
        &mut us.objs(),
        creator.handles.held_mut(),
        false,
        &mut Quota::new(&mut jobs, kcore::job::Payer::unpoliced(JobId::ROOT)),
    )
    .unwrap();
    assert_eq!(pid, 1);
    creator.obj = Some(obj);
    // (and counts in the root job's `direct`, as the kernel's loader counts its processes, JBO1)
    ipc::job_direct_up(&mut us.objs(), jobs.heads(), JobId::ROOT).unwrap();
    ksys::put_process(&mut us.procs, pid, creator);
    ProcWorld {
        us,
        jobs,
        mm,
        kernel,
    }
}

pub fn blank(mm: &mut Mm<FakeMem>, kernel: &PageTable, job: JobId) -> ksys::Process {
    ksys::Process {
        live_tids: Default::default(),
        aspace: std::sync::Arc::new(klock::aslock::AsCell::new(
            1,
            kcore::aspace::AddressSpace::new(PageTable::new_with_kernel_half(mm, kernel).unwrap()),
        )),
        handles: kcore::fbox::FBox::try_new(klock::htcell::HtCell::standalone(0, 64))
            .ok()
            .expect("a handle table"),
        tag: kcore::asid::AsTag { asid: 1, gen: 1 },
        vmos: Vec::new(),
        entry: 0,
        arg: 0,
        exit_code: None,
        teardown_deferred: false,
        teardown_next: None,
        kernel_end: None,
        exc_channel: None,
        start_sp: 0,
        obj: None,
        state: ProcState::Running,
        detached: false,
        killed: None,
        stopped: false,
        job,
        stacks: Default::default(),
        stack_hint: 0,
        libsys: Default::default(),
        clock: 0,
    }
}
