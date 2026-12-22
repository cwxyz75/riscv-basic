//! STR14 (the review): every hold node a call makes is retired, on every path. A counting `HoldNodes` stands behind the memory accessor of the calls that make nodes (`stream_create`,
//! `pager_create_vmo` with FILE); each case ends with the nodes made equal to the nodes retired plus the nodes the records still hold, and the node of a file record that went with its
//! VMO comes back as `Owed::Retired`, which the memory worker's `pager_tell` retires.
//!
//! Mutation check: drop the `retire` of the `NotFile` refusal in `stream_key` (or of `file_vmo_with_node`'s error) and the matching case fails.
use abi::rights::Rights;
use abi::status::Status;
use abi::Handle;
use kcore::aspace::{AddressSpace, Vmos};
use kcore::frame::FrameDb;
use kcore::hold::HoldNodes;
use kcore::ipc;
use kcore::job::{JobId, Jobs, Limits};
use kcore::pagetable::PageTable;
use kcore::sched::Tid;
use kcore::vmofam::{MemAccess, Sec, Single};
use kcore::Mm;
use ksys::pager::*;
use ksys::{Process, UserState};
use std::collections::BTreeSet;

mod common;
use common::FakeMem;

/// The nodes: made and retired, by id; `refuse` is how many makes are let through before the next one answers `None` (no memory).
#[derive(Default)]
struct Counting {
    next: u64,
    live: BTreeSet<Tid>,
    made: u64,
    retired: u64,
    refuse: Option<u32>,
}

impl HoldNodes for Counting {
    fn make(&mut self) -> Option<Tid> {
        if let Some(n) = &mut self.refuse {
            if *n == 0 {
                return None;
            }
            *n -= 1;
        }
        self.next += 1;
        let id = kcore::donate::hold_id(self.next);
        assert!(self.live.insert(id));
        self.made += 1;
        Some(id)
    }
    fn retire(&mut self, id: Tid) {
        assert!(
            self.live.remove(&id),
            "a node retired that is not live (or twice)"
        );
        self.retired += 1;
    }
}

/// `Single`, with the nodes of the test.
struct Acc<'a> {
    inner: Single<'a, FakeMem>,
    nodes: &'a mut Counting,
}

impl MemAccess<FakeMem> for Acc<'_> {
    fn hold_nodes(&mut self) -> &mut dyn HoldNodes {
        &mut *self.nodes
    }
    fn fam_keyed(&mut self, id: kcore::aspace::VmoRef, key: u64) -> Sec<'_, FakeMem> {
        self.inner.fam_keyed(id, key)
    }
    fn family_of(&mut self, id: kcore::aspace::VmoRef) -> Sec<'_, FakeMem> {
        self.inner.family_of(id)
    }
    fn uids(&mut self, n: u64) -> Result<u64, Status> {
        self.inner.uids(n)
    }
    fn fresh(&mut self) -> Result<Sec<'_, FakeMem>, Status> {
        self.inner.fresh()
    }
    fn jobs(&mut self) -> &Jobs {
        self.inner.jobs()
    }
    fn ledger(&mut self) -> &mut dyn kcore::job::JobsAt {
        self.inner.ledger()
    }
    fn end(&mut self) {
        self.inner.end()
    }
    fn mm(&mut self) -> &mut Mm<FakeMem> {
        self.inner.mm()
    }
    fn jobs_mm(&mut self) -> (&mut dyn kcore::job::JobsAt, &mut Mm<FakeMem>) {
        self.inner.jobs_mm()
    }
    fn transit(&mut self, delta: i64) {
        self.inner.transit(delta)
    }
    fn notices(&mut self) -> Option<Sec<'_, FakeMem>> {
        self.inner.notices()
    }
    fn reclaimable(&mut self) -> Option<Sec<'_, FakeMem>> {
        self.inner.reclaimable()
    }
    fn swappable(&mut self) -> Option<Sec<'_, FakeMem>> {
        self.inner.swappable()
    }
}

fn new_process(mm: &mut Mm<FakeMem>, kernel: &PageTable, pid: u64) -> Process {
    let mut space = AddressSpace::new(PageTable::new_with_kernel_half(mm, kernel).unwrap());
    space.set_owner_fresh(pid);
    ksys::Process::new(
        ksys::ProcParts {
            aspace: std::sync::Arc::new(klock::aslock::AsCell::new(pid, space)),
            handles: kcore::fbox::FBox::try_new(klock::htcell::HtCell::standalone(0, 1 << 16))
                .expect("a handle table"),
            job: JobId::ROOT,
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
    mm: Mm<FakeMem>,
    vmos: Vmos,
    jobs: Jobs,
    us: UserState,
    sched: kcore::jobsched::JobSchedTable,
    pager: u64,
    env: HostEnv,
    nodes: Counting,
    job: JobId,
}

fn world() -> W {
    let mut mm = Mm {
        db: FrameDb::new(3000, 400),
        mem: FakeMem::default(),
    };
    let kernel = PageTable::new(&mut mm).unwrap();
    let mut us = UserState::new();
    ksys::put_process(&us.shared.procs, 1, new_process(&mut mm, &kernel, 1));
    let mut jobs = Jobs::new();
    let (pager, _chan) = pager_create(&mut us, &mut jobs, 1, [0; 6]).unwrap();
    let env = HostEnv::new(&us, &jobs);
    let job = jobs.create(JobId::ROOT, Limits::UNLIMITED).unwrap();
    W {
        mm,
        vmos: Vmos::new(),
        jobs,
        us,
        sched: kcore::jobsched::JobSchedTable::new(),
        pager,
        env,
        nodes: Counting::default(),
        job,
    }
}

impl W {
    /// `pager_create_vmo(pager, key, content, flags, 0)`: the VMO's handle, or the status.
    fn pager_vmo(&mut self, content: u64, flags: u64) -> Result<u64, Status> {
        let UserState { shared, sec, .. } = &mut self.us;
        let ksys::Shared { reg, procs, .. } = &**shared;
        let p = procs.get(&1).unwrap();
        let cell = p.aspace.clone();
        let mut mem = Acc {
            inner: Single::new(&mut self.mm, &mut self.vmos, &mut self.jobs),
            nodes: &mut self.nodes,
        };
        let mut c = ksys::Ctx {
            objs: kcore::ipc::Kobjs::new(reg, sec),
            handles: ksys::Handles::new(&p.handles),
            job: self.job,
            aspace: cell.held_mut(),
            mem: &mut mem,
            faults: ksys::Faults::default(),
            timer: Default::default(),
            job_sched: &self.sched,
            windows: &[],
            defer_out: false,
            deferred: None,
            lent: None,
        };
        let a = [self.pager, 7, content, flags, 0, 0];
        match ksys::vmo_call(abi::syscall::PAGER_CREATE_VMO, a, &mut c) {
            Some(Ok((Some(h), _))) => Ok(h),
            Some(Ok(_)) => panic!("a handle"),
            Some(Err((s, _, _))) => Err(s),
            None => panic!("the call"),
        }
    }

    /// `stream_create(vmo, READ, 0, 0)`.
    fn stream(&mut self, vmo: u64) -> Result<Handle, Status> {
        let UserState { shared, sec, .. } = &mut self.us;
        let p = shared.procs.get(&1).unwrap();
        let mut mem = Acc {
            inner: Single::new(&mut self.mm, &mut self.vmos, &mut self.jobs),
            nodes: &mut self.nodes,
        };
        ksys::stream::create_in(
            &mut kcore::ipc::Kobjs::new(&shared.reg, sec),
            (&p.handles, self.job),
            &mut mem,
            &[vmo, abi::stream::READ, 0, 0, 0, 0],
        )
    }

    /// The memory worker's settle of the notice queue: every file record that went has its node retired.
    fn settle(&mut self) {
        loop {
            let mut mem = Acc {
                inner: Single::new(&mut self.mm, &mut self.vmos, &mut self.jobs),
                nodes: &mut self.nodes,
            };
            let Some(owed) = pager_take_owed(&mut mem) else {
                break;
            };
            if matches!(owed, Owed::Nothing) {
                continue;
            }
            pager_tell(&mut self.env, &mut mem, owed);
        }
    }

    /// A handle to an ordinary VMO of one page (no content size).
    fn plain_handle(&mut self) -> u64 {
        let id = self.vmos.create(&mut self.jobs, 1);
        let p = self.us.shared.procs.get(&1).unwrap();
        ipc::vmo_object_create_with(
            &mut kcore::ipc::Kobjs::new(&self.us.shared.reg, &mut self.us.sec),
            p.handles.held_mut(),
            id,
            Rights::VMO,
            &mut kcore::ipc::Quota::new(&mut self.jobs, kcore::job::Payer::unpoliced(JobId::ROOT)),
        )
        .unwrap()
        .0
    }

    /// The VMO a handle names.
    fn vmo_ref(&mut self, h: u64) -> kcore::aspace::VmoRef {
        let p = self.us.shared.procs.get(&1).unwrap();
        ipc::vmo_flags_of(
            kcore::ipc::Kobjs::new(&self.us.shared.reg, &mut self.us.sec).registry_for_call(),
            &p.handles,
            Handle(h),
            Rights::NONE,
        )
        .unwrap()
        .0
    }

    /// The VMO's last reference goes (what the closing of its object's last handle does): the VMO, its file record and its notes.
    fn drop_vmo(&mut self, v: kcore::aspace::VmoRef) {
        let mut mem = Acc {
            inner: Single::new(&mut self.mm, &mut self.vmos, &mut self.jobs),
            nodes: &mut self.nodes,
        };
        let f = mem.fam(v);
        let _ = f.vmos.release(f.mm, f.jobs, v.id);
        mem.end();
    }
}

/// `pager_create_vmo` FILE: a call that is refused makes no node; one that is made has one, until its VMO goes, and the memory worker's settle retires it (`Owed::Retired`).
#[test]
fn a_file_made_by_a_pager_has_a_node_until_its_vmo_goes() {
    let mut w = world();
    // (refused before the node: a file is not resizable)
    assert_eq!(
        w.pager_vmo(100, abi::vmo_flags::FILE | abi::vmo_flags::RESIZABLE),
        Err(Status::InvalidArgs)
    );
    assert_eq!((w.nodes.made, w.nodes.retired), (0, 0));
    // (no memory for the node: nothing is made)
    w.nodes.refuse = Some(0);
    assert_eq!(
        w.pager_vmo(100, abi::vmo_flags::FILE),
        Err(Status::NoMemory)
    );
    assert_eq!((w.nodes.made, w.nodes.retired), (0, 0));
    w.nodes.refuse = None;
    // (a content size past the user limit: the node was made, the record was not, and the node goes back)
    assert!(w
        .pager_vmo(abi::user::TOP + 1, abi::vmo_flags::FILE)
        .is_err());
    assert_eq!(
        w.nodes.made, w.nodes.retired,
        "a refused file gives its node back"
    );
    assert!(w.nodes.live.is_empty());
    let h = w.pager_vmo(100, abi::vmo_flags::FILE).unwrap();
    assert_eq!(w.nodes.live.len(), 1, "the file's record has its node");
    let v = w.vmo_ref(h);
    w.drop_vmo(v);
    assert_eq!(
        w.nodes.live.len(),
        1,
        "the node is owed, not yet retired (the family's section holds the record's end)"
    );
    w.settle();
    assert!(
        w.nodes.live.is_empty(),
        "the memory worker retired the node of the file that went"
    );
    assert_eq!(w.nodes.made, w.nodes.retired);
}

/// `stream_create`: a stream has its node from its record's making; a plain VMO makes its record with the stream; no memory for the node makes nothing.
#[test]
fn a_stream_has_a_node_and_a_refused_one_gives_it_back() {
    let mut w = world();
    let file = w.pager_vmo(100, abi::vmo_flags::FILE).unwrap();
    let base = w.nodes.live.len();
    // (no memory for the stream's node: nothing is made)
    w.nodes.refuse = Some(0);
    assert_eq!(w.stream(file).map(|_| ()), Err(Status::NoMemory));
    w.nodes.refuse = None;
    assert_eq!(w.nodes.live.len(), base);
    let before = (w.nodes.made, w.nodes.retired);
    let s = w.stream(file).unwrap();
    assert_eq!(w.nodes.made, before.0 + 1, "the stream's node");
    assert_eq!(w.nodes.live.len(), base + 1);
    let _ = s;
    // (STR18: a VMO made by vmo_create has a content size too: a stream over it makes its record, with the record's node, and nothing goes back)
    let plain = w.plain_handle();
    let (made, retired, live) = (w.nodes.made, w.nodes.retired, w.nodes.live.len());
    let ps = w.stream(plain).unwrap();
    let _ = ps;
    assert!(w.nodes.made > made, "the record's node and the stream's");
    assert_eq!(w.nodes.retired, retired, "none given back");
    assert_eq!((w.nodes.live.len() - live) as u64, w.nodes.made - made);
}

/// STR18 (review round 2): a stream refused after the call made the file's record leaves the record, and **only** the record: it stays until the VMO dies (one per VMO, bounded), and no node leaks. The
/// stream's own node goes back at once; the record's node is the one live node, and it is retired exactly once, when the VMO's last reference goes and the memory worker settles.
#[test]
fn a_refused_stream_leaves_the_record_it_made_and_no_node_leaks() {
    let mut w = world();
    let plain = w.plain_handle();
    let v = w.vmo_ref(plain);
    let tight = w
        .jobs
        .create(
            JobId::ROOT,
            Limits {
                objects: 0,
                ..Limits::UNLIMITED
            },
        )
        .unwrap();
    assert!(!w.vmos.has_file(v.id), "a plain VMO has no record");
    let (made, retired, live) = (w.nodes.made, w.nodes.retired, w.nodes.live.len());
    for round in 0..2 {
        let r = {
            let UserState { shared, sec, .. } = &mut w.us;
            let p = shared.procs.get(&1).unwrap();
            let mut mem = Acc {
                inner: Single::new(&mut w.mm, &mut w.vmos, &mut w.jobs),
                nodes: &mut w.nodes,
            };
            ksys::stream::create_in(
                &mut kcore::ipc::Kobjs::new(&shared.reg, sec),
                (&p.handles, tight),
                &mut mem,
                &[plain, abi::stream::READ, 0, 0, 0, 0],
            )
        };
        assert_eq!(r.map(|_| ()), Err(Status::Quota), "the object is refused");
        assert!(
            w.vmos.has_file(v.id),
            "the record stays (round {round}): one per VMO until it dies"
        );
        assert_eq!(
            w.nodes.live.len(),
            live + 1,
            "the record's node is the only one live (round {round}): the refused stream's went back"
        );
        assert_eq!(
            w.nodes.made - made,
            w.nodes.retired - retired + 1,
            "made = retired + the record's node (round {round})"
        );
    }
    // (a stream that is made uses that record and its own node only)
    let s = w.stream(plain).unwrap();
    let _ = s;
    assert_eq!(
        w.nodes.live.len(),
        live + 2,
        "the record's and the stream's"
    );
    // (the VMO's death retires the record's node, once)
    w.drop_vmo(v);
    w.drop_vmo(v);
    w.settle();
    assert_eq!(
        w.nodes.made - made,
        w.nodes.retired - retired + 1,
        "the stream's node is still its own (its handle is open); the record's is retired"
    );
}
