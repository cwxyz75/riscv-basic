//! `object_get_info(handle, topic, buffer, size) -> actual, avail` (AC5, P7, OD260): for every (kind, topic), the record's fields against the
//! object's state, INSPECT needed (and not for HANDLE_BASIC), WRONG_TYPE for a topic of another kind, INVALID_ARGS for an unknown topic, a short
//! buffer gets a prefix with `avail` exact, a bad pointer writes nothing, and handle 0 works only for THREAD.
use abi::info::{self, HandleBasic, JobInfo, ProcessInfo, ThreadInfo, VmoInfo};
use abi::rights::{ProcessRights, Rights};
use abi::status::Status;
use abi::syscall as nr;
use kcore::aspace::{AddressSpace, Vmos};
use kcore::frame::FrameDb;
use kcore::handle::HandleTable;
use kcore::ipc::{self, Quota};
use kcore::job::{IoResource, JobId, Limits, Resource, SchedLimits};
use kcore::pagetable::PageTable;
use kcore::sched::Tid;
use kcore::Mm;
use ksys::{proc_call, Machine, PCtx, Process, Reply, SchedReading};

mod common;
use common::FakeMem;

/// The test machine's figures (KLIM9): RAM, the commit limit and the room under it, in pages.
const MACHINE_RAM: u64 = 1 << 20;
const MACHINE_COMMIT: u64 = 1 << 19;
const MACHINE_ROOM: u64 = 1 << 18;

/// The calling thread's id in these tests.
const ME: Tid = 77;

/// A scheduler whose readings say whose they are: a thread's CPU time is a thousand nanoseconds per tid, its priorities follow its tid, a job's CPU
/// time is a million nanoseconds per job index.
#[derive(Default)]
struct Sched {
    /// The display names of live threads (OF6): the real machine keeps them in the scheduler's record. A tid in `gone` has ended.
    names: Vec<(Tid, kcore::name::DisplayName)>,
    gone: Vec<Tid>,
}
impl Machine for Sched {
    fn thread_name(&self, tid: Tid) -> Option<kcore::name::DisplayName> {
        if self.gone.contains(&tid) {
            return None;
        }
        Some(
            self.names
                .iter()
                .find(|(t, _)| *t == tid)
                .map(|(_, n)| *n)
                .unwrap_or_default(),
        )
    }
    fn set_thread_name(&mut self, tid: Tid, name: kcore::name::DisplayName) -> bool {
        if self.gone.contains(&tid) {
            return false;
        }
        self.names.retain(|(t, _)| *t != tid);
        self.names.push((tid, name));
        true
    }
    fn shootdown_batch(
        &mut self,
        _cell: &klock::aslock::AsCell,
        _batch: &kcore::unmapbatch::UnmapBatch,
        _remote: bool,
    ) -> usize {
        0
    }
    fn thread_cpu_ns(&self, tid: Tid) -> u64 {
        tid * 1000
    }
    fn current_thread_cpu_ns(&self) -> u64 {
        ME * 1000
    }
    fn current_tid(&self) -> Tid {
        ME
    }
    fn process_clock_ns(&self, tag: kcore::cpuclock::ClockTag) -> Option<u64> {
        (tag != 77).then_some(u64::from(tag) * 1_000_000) // (the clock with tag 77 is a stale one)
    }
    fn thread_sched(&self, tid: Tid) -> Option<SchedReading> {
        Some(SchedReading {
            base: (tid % 60) as u8 + 1,
            effective: (tid % 60) as u8 + 2,
            flags: 1,
            timer_slack: tid * 7,
        })
    }
    fn harts_online(&self) -> u64 {
        3
    }
    fn ram_pages(&self) -> u64 {
        MACHINE_RAM
    }
    fn commit_limit(&self) -> u64 {
        MACHINE_COMMIT
    }
    fn commit_room(&self) -> u64 {
        MACHINE_ROOM
    }
    fn job_subtree_cpu_ns(&self, job: JobId) -> u64 {
        u64::from(job.index()) * 1_000_000 + 1
    }
    fn job_rt_used(&self, job: JobId) -> u64 {
        u64::from(job.index()) * 7
    }
}

struct W {
    objs: kcore::ipc::KOwned,
    procs: ksys::ProcTable,
    mm: Mm<FakeMem>,
    vmos: Vmos,
    jobs: kcore::job::Jobs,
    m: Sched,
}

fn process(mm: &mut Mm<FakeMem>, kernel: &PageTable, job: JobId, pid: u64) -> Process {
    let mut space = AddressSpace::new(PageTable::new_with_kernel_half(mm, kernel).unwrap());
    space.set_owner_fresh(pid);
    space.set_meter(job);
    ksys::Process::new(
        ksys::ProcParts {
            aspace: std::sync::Arc::new(klock::aslock::AsCell::new(pid, space)),
            handles: kcore::fbox::FBox::try_new(klock::htcell::HtCell::standalone(0, 64))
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

/// The caller's buffer: one page mapped read-write at `BUF`, nothing after it.
const BUF: u64 = 0x40_0000;
const SENTINEL: u8 = 0xa5;

/// Process 1 is the caller, with a page at `BUF`; process 2 is another.
fn world() -> W {
    let mut mm = Mm {
        db: FrameDb::new(3000, 400),
        mem: FakeMem::default(),
    };
    let kernel = PageTable::new(&mut mm).unwrap();
    let procs = ksys::ProcTable::new();
    ksys::put_process(&procs, 1, process(&mut mm, &kernel, JobId::ROOT, 1));
    ksys::put_process(&procs, 2, process(&mut mm, &kernel, JobId::ROOT, 2));
    let mut w = W {
        objs: ksys::host_kobjs(),
        procs,
        mm,
        vmos: Vmos::new(),
        jobs: kcore::job::Jobs::new(),
        m: Sched::default(),
    };
    let me = w.process_handle(1);
    let v = w.vmo(1, false);
    w.ok(nr::PROCESS_MAP, [me, v, BUF, 0, 4096, 1 | 2]);
    w
}

impl W {
    fn q(jobs: &mut kcore::job::Jobs) -> Quota<'_> {
        Quota::new(jobs, kcore::job::Payer::unpoliced(JobId::ROOT))
    }
    fn handles(&mut self) -> &mut HandleTable {
        self.procs.get(&1).unwrap().handles.held_mut()
    }
    fn process_handle(&mut self, pid: u64) -> u64 {
        let p = self.procs.get(&1).unwrap();
        ipc::process_object_create_in(
            &mut self.objs.cx(),
            p.handles.held_mut(),
            pid,
            false,
            &mut Self::q(&mut self.jobs),
        )
        .unwrap()
        .0
         .0
    }
    fn vmo(&mut self, pages: u64, reserve: bool) -> u64 {
        let id = self
            .vmos
            .create_with(
                &mut self.jobs,
                pages,
                JobId::ROOT,
                reserve,
                self.vmos.host_uids(1),
            )
            .unwrap();
        let p = self.procs.get(&1).unwrap();
        ipc::vmo_object_create_in(
            &mut self.objs.cx(),
            p.handles.held_mut(),
            id,
            &mut Self::q(&mut self.jobs),
        )
        .unwrap()
        .0
    }
    fn job_handle(&mut self, id: JobId) -> u64 {
        let p = self.procs.get(&1).unwrap();
        common::job_handle_in(
            &mut self.objs.cx(),
            p.handles.held_mut(),
            &mut self.jobs,
            id,
            Rights::JOB,
        )
    }
    /// A thread of process `pid`, live as `tid` (registered and among its process's live threads).
    fn thread(&mut self, pid: u64, tid: Tid) -> (u64, kcore::object::ObjId) {
        let p = self.procs.get(&1).unwrap();
        let (h, o) = ipc::thread_object_create_in(
            &mut self.objs.cx(),
            p.handles.held_mut(),
            pid,
            &mut Self::q(&mut self.jobs),
        )
        .unwrap();
        self.procs
            .get(&pid)
            .unwrap()
            .lock()
            .live_tids
            .try_insert(tid)
            .unwrap();
        ipc::thread_set_tid(&mut self.objs.cx(), o, tid);
        (h.0, o)
    }
    /// A duplicate of `h` with `rights` only.
    fn narrowed(&mut self, h: u64, rights: Rights) -> u64 {
        let p = self.procs.get(&1).unwrap();
        p.handles
            .held_mut()
            .duplicate(&mut self.objs.cx(), abi::Handle(h), rights)
            .unwrap()
            .0
    }
    fn call(&mut self, n: usize, a: [u64; 6]) -> Reply {
        let mut c = PCtx {
            spaces: &mut ksys::Spaces::every(&self.procs).unwrap(),
            objs: self.objs.cx(),
            procs: &mut self.procs,
            me: 1,
            mem: &mut kcore::vmofam::Single::new(&mut self.mm, &mut self.vmos, &mut self.jobs),
            machine: &mut self.m,
        };
        proc_call(n, a, &mut c).expect("handled")
    }
    fn ok(&mut self, n: usize, a: [u64; 6]) -> (Option<u64>, Option<u64>) {
        self.call(n, a).expect("succeeds")
    }
    /// Fill the buffer page with the sentinel.
    fn clear(&mut self) {
        self.write(BUF, &[SENTINEL; 4096]);
    }
    fn write(&mut self, va: u64, b: &[u8]) {
        let t = self.procs.get(&1).unwrap();
        kcore::usercopy::copy_to_user_in(
            t.aspace.held_mut(),
            &mut kcore::vmofam::Single::new(&mut self.mm, &mut self.vmos, &mut self.jobs),
            va,
            b,
        )
        .unwrap();
    }
    fn read(&mut self, va: u64, len: usize) -> Vec<u8> {
        let t = self.procs.get(&1).unwrap();
        kcore::usercopy::copy_from_user_in(
            t.aspace.held_mut(),
            &mut kcore::vmofam::Single::new(&mut self.mm, &mut self.vmos, &mut self.jobs),
            va,
            len,
        )
        .unwrap()
    }
    /// `object_get_info(h, topic, BUF, size)`: the status, `actual`, `avail`, and the bytes it wrote (the buffer up to `size`).
    fn info(&mut self, h: u64, topic: u64, size: u64) -> Result<(u64, u64, Vec<u8>), Status> {
        self.clear();
        match self.call(nr::OBJECT_GET_INFO, [h, topic, BUF, size, 0, 0]) {
            Ok((a, v)) => {
                let (actual, avail) = (a.unwrap(), v.unwrap());
                let got = self.read(BUF, 4096);
                // nothing past `actual` was touched
                assert!(
                    got[actual as usize..].iter().all(|&b| b == SENTINEL),
                    "topic {topic}: nothing written past `actual`"
                );
                Ok((actual, avail, got[..actual as usize].to_vec()))
            }
            Err((s, _, _)) => {
                assert!(
                    self.read(BUF, 4096).iter().all(|&b| b == SENTINEL),
                    "topic {topic}: a refused call writes nothing"
                );
                Err(s)
            }
        }
    }
    /// The whole record of `topic`.
    fn record(&mut self, h: u64, topic: u64) -> Vec<u8> {
        let (actual, avail, bytes) = self.info(h, topic, 4096).expect("the record");
        assert_eq!(actual, avail, "a big buffer takes the whole record");
        bytes
    }
}

/// One object of each kind a topic reads, and their handles, in a world that also has a channel and an event.
struct Objects {
    vmo: u64,
    process: u64,
    thread: u64,
    job: u64,
    channel: u64,
    event: u64,
}

fn objects(w: &mut W) -> Objects {
    let vmo = w.vmo(3, false);
    let process = w.process_handle(2);
    let (thread, _) = w.thread(2, 9);
    let child = w.jobs.create(JobId::ROOT, Limits::UNLIMITED).unwrap();
    let job = w.job_handle(child);
    let (channel, _) = {
        let p = w.procs.get(&1).unwrap();
        ipc::channel_create_in(
            &mut w.objs.cx(),
            p.handles.held_mut(),
            &mut W::q(&mut w.jobs),
        )
        .unwrap()
    };
    let event = {
        let p = w.procs.get(&1).unwrap();
        ipc::event_create_in(
            &mut w.objs.cx(),
            p.handles.held_mut(),
            &mut W::q(&mut w.jobs),
        )
        .unwrap()
    };
    Objects {
        vmo,
        process,
        thread,
        job,
        channel: channel.0,
        event: event.0,
    }
}

/// The topic each object answers besides HANDLE_BASIC, with the size of its record.
fn table(o: &Objects) -> [(u64, u64, usize); 5] {
    [
        (o.vmo, info::VMO, VmoInfo::BYTES),
        (o.process, info::PROCESS, ProcessInfo::BYTES),
        (o.thread, info::THREAD, ThreadInfo::BYTES),
        (o.job, info::JOB, JobInfo::BYTES),
        (o.channel, info::CHANNEL, abi::info::ChannelInfo::BYTES),
    ]
}

#[test]
fn the_old_calls_are_gone_and_the_new_one_is_in_the_table() {
    for gone in [
        "OBJECT_INFO",
        "VMO_GET_SIZE",
        "PROCESS_INFO",
        "THREAD_INFO",
        "JOB_INFO",
        "THREAD_GET_SCHED",
    ] {
        assert!(
            nr::TABLE.iter().all(|&(c, _)| c != gone),
            "{gone} is a call"
        );
    }
    assert!(nr::TABLE.iter().any(|&(c, _)| c == "OBJECT_GET_INFO"));
}

#[test]
fn every_topic_of_its_own_kind_needs_inspect_and_handle_basic_needs_no_right() {
    let mut w = world();
    let o = objects(&mut w);
    for (h, topic, bytes) in table(&o) {
        // with INSPECT: the whole record
        assert_eq!(w.record(h, topic).len(), bytes, "topic {topic}");
        // without it: ACCESS_DENIED, nothing written
        let all = w.handles().get(abi::Handle(h)).unwrap().rights;
        let without = w.narrowed(h, Rights(all.0 & !Rights::INSPECT.0));
        assert_eq!(
            w.info(without, topic, 4096).unwrap_err(),
            Status::AccessDenied,
            "topic {topic} without INSPECT"
        );
        // HANDLE_BASIC on a handle with no right at all
        let none = w.narrowed(h, Rights::NONE);
        let b = HandleBasic::from_bytes(&w.record(none, info::HANDLE_BASIC));
        assert_eq!(b.rights, 0, "a handle with no right");
    }
}

#[test]
fn a_topic_of_another_kind_is_wrong_type_and_an_unknown_topic_is_invalid_args() {
    let mut w = world();
    let o = objects(&mut w);
    let mut handles: Vec<(u64, Option<u64>)> =
        table(&o).iter().map(|&(h, t, _)| (h, Some(t))).collect();
    handles.push((o.channel, None));
    handles.push((o.event, None));
    for &(h, own) in &handles {
        for topic in [info::VMO, info::PROCESS, info::THREAD, info::JOB] {
            if Some(topic) == own {
                continue;
            }
            assert_eq!(
                w.info(h, topic, 4096).unwrap_err(),
                Status::WrongType,
                "handle of topic {own:?} asked for topic {topic}"
            );
        }
        for topic in [info::TOPICS, info::TOPICS + 1, u64::MAX] {
            assert_eq!(w.info(h, topic, 4096).unwrap_err(), Status::InvalidArgs);
        }
        // and every kind answers HANDLE_BASIC
        assert_eq!(w.record(h, info::HANDLE_BASIC).len(), HandleBasic::BYTES);
    }
    // a handle that names nothing is BAD_HANDLE whatever the topic, an unknown one included
    for topic in [info::HANDLE_BASIC, info::VMO, info::JOB, u64::MAX] {
        assert_eq!(w.info(0x999, topic, 4096).unwrap_err(), Status::BadHandle);
    }
}

#[test]
fn handle_zero_is_the_calling_thread_for_the_thread_topic_only() {
    let mut w = world();
    let r = ThreadInfo::from_bytes(&w.record(0, info::THREAD));
    assert_eq!(
        r,
        ThreadInfo {
            state: info::state::RUNNING,
            exit_code: 0,
            cpu_ns: ME * 1000,
            tid: ME,
            base_priority: ME % 60 + 1,
            effective_priority: ME % 60 + 2,
            sched_flags: 1,
            timer_slack: ME * 7,
        }
    );
    for topic in [
        info::HANDLE_BASIC,
        info::VMO,
        info::PROCESS,
        info::JOB,
        info::TOPICS,
    ] {
        assert_eq!(
            w.info(0, topic, 4096).unwrap_err(),
            Status::BadHandle,
            "handle 0, topic {topic} (H5: no identity)"
        );
    }
}

#[test]
fn a_short_buffer_gets_a_prefix_with_avail_exact() {
    let mut w = world();
    let o = objects(&mut w);
    let mut cases: Vec<(u64, u64, usize)> = table(&o).to_vec();
    cases.push((o.channel, info::HANDLE_BASIC, HandleBasic::BYTES));
    cases.push((0, info::THREAD, ThreadInfo::BYTES));
    for (h, topic, bytes) in cases {
        let whole = w.record(h, topic);
        for size in (0..=bytes + 9).chain([4096, u64::MAX as usize]) {
            let (actual, avail, got) = w.info(h, topic, size as u64).unwrap();
            assert_eq!(
                avail as usize, bytes,
                "topic {topic}: avail is the record's size"
            );
            assert_eq!(
                actual as usize,
                size.min(bytes),
                "topic {topic}, size {size}"
            );
            assert_eq!(got[..], whole[..actual as usize], "topic {topic}: a prefix");
        }
    }
    // a size of 0 never looks at the pointer: avail only
    assert_eq!(
        w.ok(nr::OBJECT_GET_INFO, [o.job, info::JOB, 0, 0, 0, 0]),
        (Some(0), Some(JobInfo::BYTES as u64))
    );
}

#[test]
fn a_bad_pointer_writes_nothing() {
    let mut w = world();
    let o = objects(&mut w);
    let mut cases: Vec<(u64, u64)> = table(&o).iter().map(|&(h, t, _)| (h, t)).collect();
    cases.push((o.event, info::HANDLE_BASIC));
    cases.push((0, info::THREAD));
    for (h, topic) in cases {
        w.clear();
        // the record starts in the mapped page and runs past it into nothing: the first bytes must not be written
        for at in [
            BUF + 4096 - 8,
            BUF + 4096,
            0,
            8,
            abi::user::TOP - 8,
            u64::MAX - 7,
        ] {
            assert_eq!(
                w.call(nr::OBJECT_GET_INFO, [h, topic, at, 4096, 0, 0])
                    .unwrap_err()
                    .0,
                Status::InvalidArgs,
                "topic {topic} at {at:#x}"
            );
            assert!(
                w.read(BUF, 4096).iter().all(|&b| b == SENTINEL),
                "topic {topic} at {at:#x}: nothing written"
            );
        }
    }
}

#[test]
fn handle_basic_names_the_object_its_peer_its_kind_and_the_rights() {
    let mut w = world();
    let o = objects(&mut w);
    let (a, b) = {
        let p = w.procs.get(&1).unwrap();
        ipc::channel_create_in(
            &mut w.objs.cx(),
            p.handles.held_mut(),
            &mut W::q(&mut w.jobs),
        )
        .unwrap()
    };
    let ra = HandleBasic::from_bytes(&w.record(a.0, info::HANDLE_BASIC));
    let rb = HandleBasic::from_bytes(&w.record(b.0, info::HANDLE_BASIC));
    assert_ne!(ra.koid, 0);
    assert_eq!(ra.peer_koid, rb.koid, "the two ends name each other");
    assert_eq!(rb.peer_koid, ra.koid);
    assert_eq!(ra.kind, info::kind::CHANNEL);
    assert_eq!(ra.rights, u64::from(w.handles().get(a).unwrap().rights.0));
    // a duplicate names the same object; the peer is 0 once it is gone
    let dup = w.narrowed(a.0, Rights::NONE);
    assert_eq!(
        HandleBasic::from_bytes(&w.record(dup, info::HANDLE_BASIC)).koid,
        ra.koid
    );
    {
        let p = w.procs.get(&1).unwrap();
        p.handles.held_mut().close(&mut w.objs.cx(), b).unwrap();
    }
    assert_eq!(
        HandleBasic::from_bytes(&w.record(a.0, info::HANDLE_BASIC)).peer_koid,
        0
    );
    // every kind's number
    for (h, kind) in [
        (o.vmo, info::kind::VMO),
        (o.process, info::kind::PROCESS),
        (o.thread, info::kind::THREAD),
        (o.job, info::kind::JOB),
        (o.event, info::kind::EVENT),
        (o.channel, info::kind::CHANNEL),
    ] {
        let r = HandleBasic::from_bytes(&w.record(h, info::HANDLE_BASIC));
        assert_eq!(r.kind, kind);
        assert_eq!(
            r.peer_koid,
            if kind == info::kind::CHANNEL {
                r.peer_koid
            } else {
                0
            }
        );
    }
}

#[test]
fn the_vmo_topic_is_the_size_the_flags_and_the_pages_committed() {
    let mut w = world();
    let plain = w.vmo(3, false);
    let r = VmoInfo::from_bytes(&w.record(plain, info::VMO));
    assert_eq!(r.size, 3 * 4096);
    assert_eq!(r.flags, 0);
    assert_eq!(r.committed_pages, 0, "nothing touched yet");
    let reserve = w.vmo(5, true);
    let r = VmoInfo::from_bytes(&w.record(reserve, info::VMO));
    assert_eq!((r.size, r.flags), (5 * 4096, abi::vmo_flags::RESERVE));
    // the buffer's own VMO has its page committed (the test wrote it)
    let (bufvmo, id) = {
        let id = w.procs[&1]
            .aspace
            .held_ref()
            .region_at_or_after(BUF)
            .unwrap()
            .vmo;
        let p = w.procs.get(&1).unwrap();
        let h = ipc::vmo_object_create_in(
            &mut w.objs.cx(),
            p.handles.held_mut(),
            id,
            &mut W::q(&mut w.jobs),
        )
        .unwrap();
        w.vmos.retain(id.id).unwrap();
        (h.0, id)
    };
    w.clear();
    let r = VmoInfo::from_bytes(&w.record(bufvmo, info::VMO));
    assert_eq!(r.committed_pages, w.vmos.committed_pages(id.id).unwrap());
    assert_eq!(r.committed_pages, 1);
    // RESIZABLE
    let id = w
        .vmos
        .create_with(&mut w.jobs, 2, JobId::ROOT, false, w.vmos.host_uids(1))
        .unwrap();
    w.vmos.set_resizable(id.id);
    let h = {
        let p = w.procs.get(&1).unwrap();
        ipc::vmo_object_create_in(
            &mut w.objs.cx(),
            p.handles.held_mut(),
            id,
            &mut W::q(&mut w.jobs),
        )
        .unwrap()
        .0
    };
    assert_eq!(
        VmoInfo::from_bytes(&w.record(h, info::VMO)).flags,
        abi::vmo_flags::RESIZABLE
    );
}

/// DSC4: the VMO topic's flags word carries the seals in bits 32 to 39, beside what the VMO is in the low bits.
#[test]
fn the_vmo_topic_reports_the_seals_in_the_flags_word() {
    let mut w = world();
    let id = w
        .vmos
        .create_with(&mut w.jobs, 2, JobId::ROOT, false, w.vmos.host_uids(1))
        .unwrap();
    w.vmos.set_resizable(id.id);
    let h = {
        let p = w.procs.get(&1).unwrap();
        ipc::vmo_object_create_in(
            &mut w.objs.cx(),
            p.handles.held_mut(),
            id,
            &mut W::q(&mut w.jobs),
        )
        .unwrap()
        .0
    };
    let flags = |w: &mut W| VmoInfo::from_bytes(&w.record(h, info::VMO)).flags;
    assert_eq!(flags(&mut w), abi::vmo_flags::RESIZABLE);
    w.vmos
        .seal(id.id, abi::vmo_seals::SHRINK | abi::vmo_seals::WRITE)
        .unwrap();
    let f = flags(&mut w);
    assert_eq!(f & 0xffff_ffff, abi::vmo_flags::RESIZABLE, "what it is");
    assert_eq!(
        f >> 32,
        abi::vmo_seals::SHRINK | abi::vmo_seals::WRITE,
        "what is promised"
    );
    assert_eq!(
        f & abi::info::vmo_info_flags::SEAL_WRITE,
        abi::info::vmo_info_flags::SEAL_WRITE
    );
    w.vmos
        .seal(id.id, abi::vmo_seals::GROW | abi::vmo_seals::SEAL)
        .unwrap();
    assert_eq!(flags(&mut w) >> 32, abi::vmo_seals::ALL);
}

/// NR13: RESUMED rises when a stopped process goes on and falls when it is stopped again; a process never stopped shows nothing, a resume of a running one
/// changes nothing, and a process that ends while stopped shows TERMINATED only.
#[test]
fn a_process_shows_resumed_only_after_a_stop_it_went_on_from() {
    use abi::signals::{RESUMED, STOPPED, TERMINATED};
    let mut w = world();
    let ph = w.process_handle(2);
    let (pobj, ..) = ipc::process_of(
        &w.objs,
        &w.procs[&1].handles,
        abi::Handle(ph),
        Rights::INSPECT,
    )
    .unwrap();
    let word = |w: &mut W| ipc::signals_of_object(&w.objs, pobj).unwrap();
    assert_eq!(word(&mut w) & (STOPPED | RESUMED | TERMINATED), 0);
    // a resume of a running process changes nothing
    ipc::process_set_stopped(&mut w.objs.cx(), pobj, false, &|| ());
    assert_eq!(word(&mut w) & (STOPPED | RESUMED), 0);
    ipc::process_set_stopped(&mut w.objs.cx(), pobj, true, &|| ());
    assert_eq!(word(&mut w) & (STOPPED | RESUMED), STOPPED);
    ipc::process_set_stopped(&mut w.objs.cx(), pobj, false, &|| ());
    assert_eq!(word(&mut w) & (STOPPED | RESUMED), RESUMED);
    // a second resume keeps it; a stop takes it down
    ipc::process_set_stopped(&mut w.objs.cx(), pobj, false, &|| ());
    assert_eq!(word(&mut w) & (STOPPED | RESUMED), RESUMED);
    ipc::process_set_stopped(&mut w.objs.cx(), pobj, true, &|| ());
    assert_eq!(word(&mut w) & (STOPPED | RESUMED), STOPPED);
    // ended while stopped: TERMINATED only
    ipc::process_mark_terminated(&mut w.objs.cx(), pobj, 1);
    assert_eq!(word(&mut w) & (STOPPED | RESUMED | TERMINATED), TERMINATED);
}

#[test]
fn the_process_topic_is_the_state_the_exit_code_and_the_cpu_time() {
    let mut w = world();
    let ph = w.process_handle(2);
    let (pobj, target, ..) = ipc::process_of(
        &w.objs,
        &w.procs[&1].handles,
        abi::Handle(ph),
        Rights::INSPECT,
    )
    .unwrap();
    let rec = |w: &mut W| ProcessInfo::from_bytes(&w.record(ph, info::PROCESS));
    // made, not started
    w.procs
        .get(&target)
        .unwrap()
        .aspace
        .life()
        .force(kcore::procstate::CREATED, None, None);
    assert_eq!(
        rec(&mut w),
        ProcessInfo {
            state: info::state::NEW,
            exit_code: 0,
            cpu_ns: 0
        }
    );
    w.procs
        .get(&target)
        .unwrap()
        .aspace
        .life()
        .force(kcore::procstate::RUNNING, None, None);
    // two live threads: the sum of what the scheduler says
    let (_, o7) = w.thread(target, 7);
    w.thread(target, 9);
    assert_eq!(
        rec(&mut w),
        ProcessInfo {
            state: info::state::RUNNING,
            exit_code: 0,
            cpu_ns: 16_000
        }
    );
    // stopped
    ipc::process_set_stopped(&mut w.objs.cx(), pobj, true, &|| ());
    assert_eq!(rec(&mut w).state, info::state::SUSPENDED);
    ipc::process_set_stopped(&mut w.objs.cx(), pobj, false, &|| ());
    // thread 7 ends having run 5 us: ended plus live
    w.procs.get(&target).unwrap().lock().live_tids.remove(&7);
    ipc::thread_cpu_final(&mut w.objs.cx(), Some(o7), Some(pobj), 5000);
    assert_eq!(rec(&mut w).cpu_ns, 14_000);
    // a process with a CPU clock (OF2) reports the clock's total, which counts what the sum leaves out (a thread that ended before the process had an object); a stale
    // clock, or none, leaves the sum
    ipc::process_set_clock(&mut w.objs.cx(), pobj, 3);
    assert_eq!(rec(&mut w).cpu_ns, 3_000_000);
    ipc::process_set_clock(&mut w.objs.cx(), pobj, 77);
    assert_eq!(rec(&mut w).cpu_ns, 14_000);
    ipc::process_set_clock(&mut w.objs.cx(), pobj, 3);
    // over: the exit code (a negative one sign-extended), and the total the object keeps
    ipc::process_mark_terminated(&mut w.objs.cx(), pobj, -1001);
    assert_eq!(
        rec(&mut w),
        ProcessInfo {
            state: info::state::ENDED,
            exit_code: -1001i64 as u64,
            cpu_ns: 5000
        }
    );
    // the process handle `process_self` gives has INSPECT and no START: the topic needs only INSPECT
    let view = w.narrowed(ph, Rights::INSPECT);
    assert_eq!(
        rec(&mut w),
        ProcessInfo::from_bytes(&w.record(view, info::PROCESS))
    );
    let no_inspect = w.narrowed(ph, ProcessRights::START.rights());
    assert_eq!(
        w.info(no_inspect, info::PROCESS, 64).unwrap_err(),
        Status::AccessDenied
    );
}

#[test]
fn the_thread_topic_is_the_state_the_exit_code_the_cpu_time_the_tid_and_the_priorities() {
    let mut w = world();
    let (h, o) = w.thread(2, 9);
    let rec = |w: &mut W| ThreadInfo::from_bytes(&w.record(h, info::THREAD));
    assert_eq!(
        rec(&mut w),
        ThreadInfo {
            state: info::state::RUNNING,
            exit_code: 0,
            cpu_ns: 9000,
            tid: 9,
            base_priority: 10,
            effective_priority: 11,
            sched_flags: 1,
            timer_slack: 63,
        }
    );
    ipc::thread_set_stop(
        &mut w.objs.cx(),
        o,
        kcore::suspend::Words {
            suspended: true,
            at_user: false,
        },
    );
    assert_eq!(rec(&mut w).state, info::state::SUSPENDED);
    ipc::thread_set_stop(
        &mut w.objs.cx(),
        o,
        kcore::suspend::Words {
            suspended: false,
            at_user: false,
        },
    );
    // it ends: its final time and code from the object, no priorities (the scheduler has forgotten it)
    w.procs.get(&2).unwrap().lock().live_tids.remove(&9);
    ipc::thread_cpu_final(&mut w.objs.cx(), Some(o), None, 4321);
    ipc::thread_mark_terminated(&mut w.objs.cx(), o, -3);
    assert_eq!(
        rec(&mut w),
        ThreadInfo {
            state: info::state::ENDED,
            exit_code: -3i64 as u64,
            cpu_ns: 4321,
            tid: 9,
            base_priority: 0,
            effective_priority: 0,
            sched_flags: 0,
            timer_slack: 0,
        }
    );
}

#[test]
fn the_job_topic_is_every_reading_of_the_job_in_one_record() {
    let mut w = world();
    let mut limits = Limits::UNLIMITED;
    limits.pages = 100;
    limits.processes = 4;
    limits.regions = 50;
    limits.io_pages = 6;
    limits.deny = abi::deny::SOCKET;
    let child = w.jobs.create(JobId::ROOT, limits).unwrap();
    let mut l2 = Limits::UNLIMITED;
    l2.deny = abi::deny::PORT;
    let grandchild = w.jobs.create(child, l2).unwrap();
    w.jobs
        .set_sched(
            child,
            SchedLimits {
                max_prio: 40,
                rt_budget: 1_000_000,
                cpu_weight: 7,
            },
        )
        .unwrap();
    w.jobs.set_nonpaged(child).unwrap();
    w.jobs.charge(grandchild, Resource::Pages, 12).unwrap();
    w.jobs
        .charge_io(grandchild, IoResource::MappedPages, 2)
        .unwrap();
    let h = w.job_handle(child);
    let r = JobInfo::from_bytes(&w.record(h, info::JOB));
    let u = w.jobs.usage(child).unwrap();
    assert_eq!(r.pages_used, 12, "a charge below counts");
    assert_eq!(r.pages_used, u.get(Resource::Pages));
    assert_eq!(r.pages_limit, 100);
    assert_eq!(
        (r.processes_used, r.processes_limit),
        (u.get(Resource::Processes), 4)
    );
    assert_eq!(
        (r.threads_used, r.threads_limit),
        (u.get(Resource::Threads), u64::MAX)
    );
    assert_eq!(r.jobs_used, 1, "the grandchild");
    assert_eq!(r.objects_used, u.get(Resource::Objects));
    assert_eq!(r.ipc_bytes_used, u.get(Resource::IpcBytes));
    assert_eq!(r.kernel_bytes_used, u.get(Resource::KernelBytes));
    assert_eq!(r.kernel_bytes_limit, 100 * 4096 / 8, "the derived default");
    assert_eq!((r.large_pages_used, r.large_pages_limit), (0, u64::MAX));
    assert_eq!((r.max_prio, r.rt_budget, r.cpu_weight), (40, 1_000_000, 7));
    assert_eq!(r.processors, 3);
    assert_eq!(r.rt_used, u64::from(child.index()) * 7);
    assert_eq!(
        r.cpu_ns,
        u64::from(child.index()) * 1_000_000 + 1,
        "the machine's reading of the job's subtree (KLIM12: one load; the charging table adds the jobs below)"
    );
    assert_eq!(r.regions_limit, 50);
    assert_eq!((r.io_pages_used, r.io_pages_limit), (2, 6));
    assert_eq!((r.io_vectors_used, r.io_vectors_limit), (0, u64::MAX));
    assert_eq!((r.nonpaged, r.nonpaged_own), (1, 1));
    assert_eq!(
        (r.deny_own, r.deny_effective),
        (abi::deny::SOCKET, abi::deny::SOCKET)
    );
    // the grandchild: inherited NONPAGED and policy, the smallest region limit along the ancestors
    let g = w.job_handle(grandchild);
    let r = JobInfo::from_bytes(&w.record(g, info::JOB));
    assert_eq!((r.nonpaged, r.nonpaged_own), (1, 0));
    assert_eq!(
        (r.deny_own, r.deny_effective),
        (abi::deny::PORT, abi::deny::PORT | abi::deny::SOCKET)
    );
    assert_eq!(r.regions_limit, 50);
    assert_eq!(r.io_pages_limit, 6);
    // the root job: no limit beyond the backstop
    let root = w.job_handle(JobId::ROOT);
    let r = JobInfo::from_bytes(&w.record(root, info::JOB));
    assert_eq!(r.regions_limit, abi::limits::MAX_REGIONS as u64);
}

/// KLIM9: the page limit in force, the room under it and the depth follow the chain of ancestors, and no limit anywhere reads the machine's.
#[test]
fn the_job_topic_reads_the_page_limit_in_force_the_room_and_the_depth() {
    let mut w = world();
    let mut limits = Limits::UNLIMITED;
    limits.pages = 1000;
    let a = w.jobs.create(JobId::ROOT, limits).unwrap();
    let b = w.jobs.create(a, Limits::UNLIMITED).unwrap();
    w.jobs.charge(b, Resource::Pages, 12).unwrap();
    let read = |w: &mut W, id: JobId| {
        let h = w.job_handle(id);
        JobInfo::from_bytes(&w.record(h, info::JOB))
    };
    let r = read(&mut w, b);
    assert_eq!(r.pages_limit, u64::MAX, "B has no limit of its own");
    assert_eq!(r.pages_in_force, 1000, "A's");
    assert_eq!(r.pages_room, 1000 - w.jobs.usage(a).unwrap().pages);
    assert_eq!(r.pages_room, 988);
    let r = read(&mut w, a);
    assert_eq!((r.pages_in_force, r.pages_room), (1000, 988));
    // no limit on the chain: the machine's commit limit and room
    let r = read(&mut w, JobId::ROOT);
    assert_eq!(
        (r.pages_in_force, r.pages_room),
        (MACHINE_COMMIT, MACHINE_ROOM)
    );
    // a limit above the machine's is the machine's
    let mut big = Limits::UNLIMITED;
    big.pages = MACHINE_COMMIT * 2;
    let c = w.jobs.create(JobId::ROOT, big).unwrap();
    let r = read(&mut w, c);
    assert_eq!(
        (r.pages_in_force, r.pages_room),
        (MACHINE_COMMIT, MACHINE_ROOM)
    );
    // the depth: the root is 1
    let depths: Vec<u64> = [JobId::ROOT, a, b]
        .into_iter()
        .map(|id| read(&mut w, id).depth)
        .collect();
    assert_eq!(depths, [1, 2, 3]);
    // a limit set lower down and used up: the room is the smallest along the chain
    let mut tight = Limits::UNLIMITED;
    tight.pages = 5;
    let d = w.jobs.create(b, tight).unwrap();
    w.jobs.charge(d, Resource::Pages, 5).unwrap();
    let r = read(&mut w, d);
    assert_eq!((r.pages_in_force, r.pages_room, r.depth), (5, 0, 4));
}

/// KLIM9: the MACHINE topic is handle 0 only, needs no right, and reads the machine's four figures.
#[test]
fn the_machine_topic_is_handle_zero_and_the_machines_four_figures() {
    let mut w = world();
    let r = abi::info::MachineInfo::from_bytes(&w.record(0, info::MACHINE));
    assert_eq!(
        r,
        abi::info::MachineInfo {
            ram_pages: MACHINE_RAM,
            commit_limit: MACHINE_COMMIT,
            commit_room: MACHINE_ROOM,
            harts_online: 3,
        }
    );
    assert_eq!(
        w.record(0, info::MACHINE).len(),
        abi::info::MachineInfo::BYTES
    );
    // any other handle is INVALID_ARGS, whatever it names (or does not)
    let o = objects(&mut w);
    for h in [o.vmo, o.process, o.thread, o.job, o.channel, o.event, 0x999] {
        assert_eq!(
            w.info(h, info::MACHINE, 4096).unwrap_err(),
            Status::InvalidArgs,
            "handle {h}"
        );
    }
    // a handle with no right at all still reads topics of the others as before (the MACHINE check is on the handle, not its rights)
    let bare = w.narrowed(o.job, Rights::NONE);
    assert_eq!(
        w.info(bare, info::MACHINE, 4096).unwrap_err(),
        Status::InvalidArgs
    );
}

/// J1: reading charges nothing, and a reading settles the credits owed first (the objects closed before it are not counted).
#[test]
fn reading_charges_nothing_and_settles_first() {
    let mut w = world();
    let o = objects(&mut w);
    let before = w.jobs.usage(JobId::ROOT).unwrap();
    for (h, topic, _) in table(&o) {
        w.record(h, topic);
        w.record(h, info::HANDLE_BASIC);
    }
    w.record(0, info::THREAD);
    for r in [
        Resource::Objects,
        Resource::Pages,
        Resource::KernelBytes,
        Resource::IpcBytes,
    ] {
        assert_eq!(
            w.jobs.usage(JobId::ROOT).unwrap().get(r),
            before.get(r),
            "{r:?}"
        );
    }
    // an event closed: the JOB reading of the root counts one object fewer at once
    let root = w.job_handle(JobId::ROOT);
    let n = JobInfo::from_bytes(&w.record(root, info::JOB)).objects_used;
    {
        let p = w.procs.get(&1).unwrap();
        p.handles
            .held_mut()
            .close(&mut w.objs.cx(), abi::Handle(o.event))
            .unwrap();
    }
    assert_eq!(
        JobInfo::from_bytes(&w.record(root, info::JOB)).objects_used,
        n - 1
    );
}

// ---- OF6: display names ----
//
// A name is for display only (NM1). These rows hold the call and the topic: every kind that has a name, the order of the checks, the replacement being whole,
// the refusals leaving the old name, and that a name is not an identity (two objects may share one, and a process has one name whichever of its objects is used).

/// The NAME topic's record as (length, bytes).
fn name_of(w: &mut W, h: u64) -> Vec<u8> {
    let rec = w.record(h, info::NAME);
    assert_eq!(rec.len(), info::NameInfo::BYTES);
    let r = info::NameInfo::from_bytes(rec.as_slice().try_into().unwrap());
    // (the bytes past the length are zero)
    assert!(rec[8 + r.as_bytes().len()..].iter().all(|&b| b == 0));
    r.as_bytes().to_vec()
}

/// `object_set_name(h, bytes)` with the bytes copied to the buffer page first.
fn set_name(w: &mut W, h: u64, bytes: &[u8]) -> Result<(), Status> {
    w.write(BUF + 2048, bytes);
    w.call(
        nr::OBJECT_SET_NAME,
        [h, BUF + 2048, bytes.len() as u64, 0, 0, 0],
    )
    .map(|_| ())
    .map_err(|(s, _, _)| s)
}

/// A handle of each nameable kind: (label, handle).
fn nameable(w: &mut W) -> Vec<(&'static str, u64)> {
    let o = objects(w);
    let port = {
        let p = w.procs.get(&1).unwrap();
        ipc::port_create_in(
            &mut w.objs.cx(),
            p.handles.held_mut(),
            &mut W::q(&mut w.jobs),
        )
        .unwrap()
        .0
    };
    let timer = {
        let p = w.procs.get(&1).unwrap();
        ipc::timer_create_in(
            &mut w.objs.cx(),
            p.handles.held_mut(),
            &kcore::timer::Env {
                now: 0,
                hart: 0,
                slack: 0,
            },
            &mut W::q(&mut w.jobs),
        )
        .unwrap()
        .0
    };
    vec![
        ("vmo", o.vmo),
        ("process", o.process),
        ("thread", o.thread),
        ("job", o.job),
        ("channel", o.channel),
        ("port", port),
        ("timer", timer),
    ]
}

#[test]
fn a_name_is_empty_at_first_and_set_and_read_for_every_kind_that_has_one() {
    let mut w = world();
    for (kind, h) in nameable(&mut w) {
        assert!(name_of(&mut w, h).is_empty(), "{kind}: empty at first");
        set_name(&mut w, h, b"alpha").unwrap();
        assert_eq!(name_of(&mut w, h), b"alpha", "{kind}");
        // replaced whole: nothing of the longer name is left
        set_name(&mut w, h, b"b").unwrap();
        assert_eq!(name_of(&mut w, h), b"b", "{kind}: replaced whole");
        // 32 bytes exactly is the longest; the empty name is valid and clears it
        set_name(&mut w, h, &[b'z'; 32]).unwrap();
        assert_eq!(name_of(&mut w, h), vec![b'z'; 32], "{kind}: 32 bytes");
        set_name(&mut w, h, "p\u{e9}p\u{e9}".as_bytes()).unwrap();
        assert_eq!(name_of(&mut w, h), "p\u{e9}p\u{e9}".as_bytes(), "{kind}");
        set_name(&mut w, h, b"").unwrap();
        assert!(name_of(&mut w, h).is_empty(), "{kind}: the empty name");
        // the record is the length and the bytes: a short buffer gets a prefix with `avail` exact
        set_name(&mut w, h, b"hello").unwrap();
        let (actual, avail, bytes) = w.info(h, info::NAME, 8).unwrap();
        assert_eq!((actual, avail), (8, info::NameInfo::BYTES as u64), "{kind}");
        assert_eq!(bytes, 5u64.to_le_bytes(), "{kind}");
    }
}

#[test]
fn a_name_is_refused_when_it_is_too_long_or_has_a_control_character_and_the_old_name_stays() {
    let mut w = world();
    for (kind, h) in nameable(&mut w) {
        set_name(&mut w, h, b"keep").unwrap();
        let mut bad: Vec<Vec<u8>> = vec![
            vec![b'a'; 33],
            b"a\nb".to_vec(),
            b"a\0b".to_vec(),
            b"\x1b[31m".to_vec(),
            b"tab\there".to_vec(),
            b"del\x7f".to_vec(),
            vec![0xff, 0xfe],
            "c1\u{85}".as_bytes().to_vec(),
            "ls\u{2028}".as_bytes().to_vec(),
            "bidi\u{202e}".as_bytes().to_vec(),
        ];
        // (a multi-byte character cut by the limit is not UTF-8)
        let mut cut = vec![b'a'; 31];
        cut.push(0xc3);
        bad.push(cut);
        for b in bad {
            assert_eq!(
                set_name(&mut w, h, &b),
                Err(Status::InvalidArgs),
                "{kind}: {b:?}"
            );
            assert_eq!(name_of(&mut w, h), b"keep", "{kind}: {b:?} left the name");
        }
        // a length past 32 is refused before the pointer is looked at
        assert_eq!(
            w.call(nr::OBJECT_SET_NAME, [h, 0, 33, 0, 0, 0])
                .unwrap_err()
                .0,
            Status::InvalidArgs
        );
        assert_eq!(
            w.call(nr::OBJECT_SET_NAME, [h, 0, u64::MAX, 0, 0, 0])
                .unwrap_err()
                .0,
            Status::InvalidArgs
        );
        // a bad pointer is INVALID_ARGS and changes nothing; an empty name reads nothing, so any pointer will do
        assert_eq!(
            w.call(nr::OBJECT_SET_NAME, [h, 0x10, 4, 0, 0, 0])
                .unwrap_err()
                .0,
            Status::InvalidArgs,
            "{kind}"
        );
        assert_eq!(name_of(&mut w, h), b"keep", "{kind}: a bad pointer");
        w.ok(nr::OBJECT_SET_NAME, [h, 0, 0, 0, 0, 0]);
        assert!(name_of(&mut w, h).is_empty(), "{kind}: empty, pointer 0");
    }
}

#[test]
fn the_checks_run_bad_handle_wrong_type_access_denied_then_the_arguments() {
    let mut w = world();
    let o = objects(&mut w);
    let kinds = nameable(&mut w);
    // a handle that names nothing: BAD_HANDLE whatever the length
    for len in [0, 5, 33, u64::MAX] {
        assert_eq!(
            w.call(nr::OBJECT_SET_NAME, [0x999, BUF, len, 0, 0, 0])
                .unwrap_err()
                .0,
            Status::BadHandle
        );
    }
    // an event has no name: WRONG_TYPE for both the call and the topic, before the rights and the length
    assert_eq!(
        w.call(nr::OBJECT_SET_NAME, [o.event, BUF, 99, 0, 0, 0])
            .unwrap_err()
            .0,
        Status::WrongType
    );
    assert_eq!(
        w.info(o.event, info::NAME, 4096).unwrap_err(),
        Status::WrongType
    );
    let none = w.narrowed(o.event, Rights::NONE);
    assert_eq!(
        w.call(nr::OBJECT_SET_NAME, [none, BUF, 1, 0, 0, 0])
            .unwrap_err()
            .0,
        Status::WrongType
    );
    for (kind, h) in kinds {
        let all = w.handles().get(abi::Handle(h)).unwrap().rights;
        assert!(
            all.contains(Rights::SET_NAME),
            "{kind}: the default rights set a name"
        );
        assert!(all.contains(Rights::INSPECT), "{kind}: and read it");
        // without SET_NAME: ACCESS_DENIED before the length is looked at; INSPECT alone reads
        let ro = w.narrowed(h, Rights(all.0 & !Rights::SET_NAME.0));
        assert_eq!(
            w.call(nr::OBJECT_SET_NAME, [ro, BUF, 99, 0, 0, 0])
                .unwrap_err()
                .0,
            Status::AccessDenied,
            "{kind}"
        );
        assert!(name_of(&mut w, ro).is_empty(), "{kind}: INSPECT reads it");
        // without INSPECT: the topic is ACCESS_DENIED, and SET_NAME alone sets (a name is written blind)
        let wo = w.narrowed(h, Rights(all.0 & !Rights::INSPECT.0));
        assert_eq!(
            w.info(wo, info::NAME, 4096).unwrap_err(),
            Status::AccessDenied,
            "{kind}"
        );
        set_name(&mut w, wo, b"blind").unwrap();
        assert_eq!(name_of(&mut w, h), b"blind", "{kind}");
        // no rights at all: both refused
        let nothing = w.narrowed(h, Rights::NONE);
        assert_eq!(set_name(&mut w, nothing, b"x"), Err(Status::AccessDenied));
        assert_eq!(
            w.info(nothing, info::NAME, 4096).unwrap_err(),
            Status::AccessDenied
        );
    }
}

#[test]
fn handle_zero_names_the_calling_thread_for_the_name_topic_and_the_call() {
    let mut w = world();
    assert!(name_of(&mut w, 0).is_empty());
    set_name(&mut w, 0, b"main").unwrap();
    assert_eq!(name_of(&mut w, 0), b"main");
    assert_eq!(w.m.names.len(), 1, "the machine's record of thread ME");
    // a thread handle to the same kernel thread reads the same name
    let (th, _) = w.thread(1, ME);
    assert_eq!(name_of(&mut w, th), b"main");
    set_name(&mut w, th, b"renamed").unwrap();
    assert_eq!(name_of(&mut w, 0), b"renamed");
    // the other topics still do not take handle 0
    assert_eq!(w.info(0, info::VMO, 4096).unwrap_err(), Status::BadHandle);
}

#[test]
fn a_thread_that_has_ended_has_no_name_to_set_and_reads_empty() {
    let mut w = world();
    let (th, obj) = w.thread(2, 9);
    set_name(&mut w, th, b"worker").unwrap();
    assert_eq!(name_of(&mut w, th), b"worker");
    // ended: the object says terminated
    ipc::thread_mark_terminated(&mut w.objs.cx(), obj, 0);
    assert_eq!(set_name(&mut w, th, b"late"), Err(Status::BadState));
    assert!(name_of(&mut w, th).is_empty());
    // ended with its process (the object not marked): the scheduler no longer knows the tid
    let (th2, _) = w.thread(2, 10);
    set_name(&mut w, th2, b"w2").unwrap();
    w.m.gone.push(10);
    assert_eq!(set_name(&mut w, th2, b"late"), Err(Status::BadState));
    assert!(name_of(&mut w, th2).is_empty());
    // a thread with no tid yet (not registered)
    let p = w.procs.get(&1).unwrap();
    let (h3, _) = ipc::thread_object_create_in(
        &mut w.objs.cx(),
        p.handles.held_mut(),
        2,
        &mut W::q(&mut w.jobs),
    )
    .unwrap();
    assert_eq!(set_name(&mut w, h3.0, b"x"), Err(Status::BadState));
}

#[test]
fn a_name_is_not_an_identity_two_objects_share_one_and_a_process_has_one_name() {
    let mut w = world();
    // not unique: the same name on two objects of a kind is fine and neither is "the" owner of it
    let a = w.vmo(1, false);
    let b = w.vmo(1, false);
    set_name(&mut w, a, b"same").unwrap();
    set_name(&mut w, b, b"same").unwrap();
    set_name(&mut w, a, b"other").unwrap();
    assert_eq!(
        name_of(&mut w, b),
        b"same",
        "naming one VMO changes no other"
    );
    // a duplicate of a handle is the same object: the same name
    let a2 = w.narrowed(a, Rights::SAME);
    assert_eq!(name_of(&mut w, a2), b"other");
    // a process has one name though it has two objects (the creator's and a `process_self` view): the name is the process's own object's, while it is in the table
    let first = w.process_handle(2);
    let first_obj = w.handles().get(abi::Handle(first)).unwrap().obj;
    w.procs.get(&2).unwrap().set_obj(first_obj);
    let view = w.process_handle(2);
    set_name(&mut w, view, b"daemon").unwrap();
    assert_eq!(name_of(&mut w, first), b"daemon");
    set_name(&mut w, first, b"daemon2").unwrap();
    assert_eq!(name_of(&mut w, view), b"daemon2");
    // (the view's own record was never written)
    let view_obj = w.handles().get(abi::Handle(view)).unwrap().obj;
    assert_eq!(
        w.objs.with_obj(
            view_obj,
            |o| matches!(o, ipc::KObj::Process(p) if p.name.as_bytes().is_empty())
        ),
        Some(true)
    );
}

#[test]
fn naming_changes_no_other_record_and_charges_nothing() {
    let mut w = world();
    let kinds = nameable(&mut w);
    let before: Vec<Vec<u8>> = kinds
        .iter()
        .map(|&(_, h)| w.record(h, info::HANDLE_BASIC))
        .collect();
    let used = w
        .jobs
        .usage(JobId::ROOT)
        .map(|u| u.get(Resource::KernelBytes));
    for &(_, h) in &kinds {
        set_name(&mut w, h, b"a name").unwrap();
    }
    let after: Vec<Vec<u8>> = kinds
        .iter()
        .map(|&(_, h)| w.record(h, info::HANDLE_BASIC))
        .collect();
    assert_eq!(before, after, "HANDLE_BASIC is untouched by a name");
    assert_eq!(
        w.jobs
            .usage(JobId::ROOT)
            .map(|u| u.get(Resource::KernelBytes)),
        used,
        "a name is in the record: nothing is charged"
    );
}

/// KLIM6: the CHANNEL topic reads the end's inbound queue: nothing queued and the default capacity to begin with, the capacity as `channel_set_capacity` set it
/// (what `getsockopt(SO_RCVBUF)` reads), the cost and the messages after a write to the peer. It needs INSPECT, and only a channel end answers it.
#[test]
fn the_channel_topic_reads_the_queue_and_the_capacity() {
    let mut w = world();
    let o = objects(&mut w);
    let r = abi::info::ChannelInfo::from_bytes(&w.record(o.channel, info::CHANNEL));
    assert_eq!(
        r,
        abi::info::ChannelInfo {
            queued_cost: 0,
            queued_messages: 0,
            capacity: abi::limits::CHANNEL_CAPACITY_DEFAULT as u64,
        }
    );
    {
        let p = w.procs.get(&1).unwrap();
        ipc::channel_set_capacity(
            &mut w.objs.cx(),
            p.handles.held_ref(),
            abi::Handle(o.channel),
            1 << 20,
        )
        .unwrap();
    }
    let r = abi::info::ChannelInfo::from_bytes(&w.record(o.channel, info::CHANNEL));
    assert_eq!(r.capacity, 1 << 20);
    for h in [o.vmo, o.process, o.thread, o.job, o.event] {
        assert_eq!(
            w.info(h, info::CHANNEL, 4096).unwrap_err(),
            Status::WrongType,
            "handle {h}"
        );
    }
}
