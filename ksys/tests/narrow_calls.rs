//! T304 (T204): the calls that touch no memory run over a context that holds none. `ObjCtx` carries the handles and the registry, `JobCtx`
//! adds the job ledger; neither has an `Mm`, a `Vmos` or an address space, so these tests build no machine at all: the split is the proof
//! that the kernel may run them without the `VMO` and `FRAME` locks (and the first without `JOBS`).
use abi::rights::Rights;
use abi::signals;
use abi::status::Status;
use abi::syscall as nr;
use kcore::handle::HandleTable;
use kcore::ipc::Kobjs;
use kcore::job::{JobId, Jobs, Resource};
use ksys::{
    ledger_call, ledger_call_of, obj_call, Faults, JobCtx, LedgerCall, ObjCtx, Reply, Staged,
};

/// The kernel state these calls see: a registry, one process's handles and the ledger. No memory.
struct Bare {
    objs: Kobjs,
    handles: HandleTable,
    jobs: Jobs,
    sched: kcore::jobsched::JobSchedTable,
}

impl Bare {
    fn new() -> Bare {
        Bare {
            objs: Kobjs::new(),
            handles: HandleTable::new(64),
            jobs: Jobs::new(),
            sched: kcore::jobsched::JobSchedTable::new(),
        }
    }
    fn obj(&mut self, n: usize, a: [u64; 6]) -> Option<Reply> {
        obj_call(
            n,
            a,
            &mut ObjCtx {
                objs: &mut self.objs,
                handles: &mut self.handles,
                job: JobId::ROOT,
                faults: Faults::default(),
            },
        )
    }
    fn ledger(&mut self, call: LedgerCall, a: [u64; 6]) -> Reply {
        ledger_call(
            call,
            a,
            &mut JobCtx {
                o: ObjCtx {
                    objs: &mut self.objs,
                    handles: &mut self.handles,
                    job: JobId::ROOT,
                    faults: Faults::default(),
                },
                jobs: &mut self.jobs,
                harts_online: 2,
                job_sched: &self.sched,
                clock: || 0,
            },
        )
    }
    fn ledger_n(&mut self, n: usize, a: [u64; 6]) -> Reply {
        let call = ledger_call_of(n, None).expect("a ledger call");
        self.ledger(call, a)
    }
    fn objects(&self) -> u64 {
        self.jobs.usage(JobId::ROOT).unwrap().get(Resource::Objects)
    }
}

#[test]
fn handle_and_event_calls_run_with_no_memory_and_no_ledger() {
    let mut b = Bare::new();
    let (ev, _) = b.ledger_n(nr::EVENT_CREATE, [0; 6]).unwrap();
    let ev = ev.unwrap();
    let charged = b.objects();
    assert!(charged >= 1, "the event is charged to the job");
    for _ in 0..100 {
        let (d, _) = b
            .obj(
                nr::HANDLE_DUPLICATE,
                [ev, u64::from(Rights::SAME.0), 0, 0, 0, 0],
            )
            .expect("a call over the handles alone")
            .unwrap();
        b.obj(nr::HANDLE_CLOSE, [d.unwrap(), 0, 0, 0, 0, 0])
            .unwrap()
            .unwrap();
    }
    let set = signals::USER_MASK & (signals::USER_MASK >> 7);
    b.obj(nr::EVENT_SIGNAL, [ev, 0, u64::from(set), 0, 0, 0])
        .unwrap()
        .unwrap();
    let (s, _) = b
        .obj(nr::OBJECT_SIGNALS, [ev, 0, 0, 0, 0, 0])
        .unwrap()
        .unwrap();
    assert_eq!(s.unwrap() as u32 & set, set);
    let (koid, _) = b
        .obj(nr::OBJECT_INFO, [ev, 0, 0, 0, 0, 0])
        .unwrap()
        .unwrap();
    assert_ne!(koid, Some(0));
    let (r, _) = b
        .obj(
            nr::HANDLE_REPLACE,
            [ev, u64::from(Rights::SAME.0), 0, 0, 0, 0],
        )
        .unwrap()
        .unwrap();
    assert_eq!(
        b.obj(nr::HANDLE_CLOSE, [ev, 0, 0, 0, 0, 0]).unwrap(),
        Err((Status::BadHandle, None, None))
    );
    assert_eq!(b.objects(), charged, "nothing here charged or credited");
    b.obj(nr::HANDLE_CLOSE, [r.unwrap(), 0, 0, 0, 0, 0])
        .unwrap()
        .unwrap();
    // (a socket's shutdown: over the handles alone too)
    let (s0, _) = b.ledger_n(nr::SOCKET_CREATE, [0; 6]).unwrap();
    b.obj(nr::SOCKET_SHUTDOWN, [s0.unwrap(), 0, 0, 0, 0, 0])
        .unwrap()
        .unwrap();
}

#[test]
fn creating_calls_and_ports_run_over_the_ledger_alone() {
    let mut b = Bare::new();
    let before = b.objects();
    let (c0, c1) = b.ledger_n(nr::CHANNEL_CREATE, [0; 6]).unwrap();
    let (port, _) = b.ledger_n(nr::PORT_CREATE, [0; 6]).unwrap();
    let (ev, _) = b.ledger_n(nr::EVENT_CREATE, [0; 6]).unwrap();
    assert!(b.objects() > before, "the objects are charged");
    let (port, ev) = (port.unwrap(), ev.unwrap());
    let user = signals::USER_MASK & (signals::USER_MASK >> 7);
    b.ledger_n(nr::PORT_BIND, [port, ev, u64::from(user), 7, 0, 0])
        .unwrap();
    b.ledger_n(nr::PORT_REARM, [port, 7, 0, 0, 0, 0]).unwrap();
    b.ledger_n(nr::PORT_UNBIND, [port, 7, 0, 0, 0, 0]).unwrap();
    // a staged write (its bytes copied in before the call: T215) needs no memory either
    let st = Staged {
        data: b"over the ledger".to_vec(),
        handles: Vec::new(),
    };
    let call = ledger_call_of(nr::CHANNEL_WRITE, Some(st)).unwrap();
    b.ledger(call, [c0.unwrap(), 0, 15, 0, 0, 0]).unwrap();
    assert_eq!(
        b.obj(nr::OBJECT_SIGNALS, [c1.unwrap(), 0, 0, 0, 0, 0])
            .unwrap()
            .unwrap()
            .0
            .unwrap() as u32
            & signals::READABLE,
        signals::READABLE
    );
    // job_info reads the ledger alone
    let root = h_root(&mut b);
    let (used, _) = b.ledger_n(nr::JOB_INFO, [root, 4, 0, 0, 0, 0]).unwrap();
    assert_eq!(used, Some(b.objects()));
}

/// A handle to the root job with INSPECT (what `job_info` needs), made in the registry directly.
fn h_root(b: &mut Bare) -> u64 {
    kcore::ipc::job_object_create(
        &mut b.objs,
        &mut b.handles,
        JobId::ROOT,
        Rights::JOB,
        &mut kcore::ipc::Quota {
            jobs: &mut b.jobs,
            job: None,
        },
    )
    .unwrap()
    .0
}

#[test]
fn calls_that_copy_memory_are_neither_kind() {
    let mut b = Bare::new();
    for n in [
        nr::CHANNEL_READ,
        nr::CHANNEL_READ_TXID,
        nr::SOCKET_READ,
        nr::CHANNEL_WRITE,
        nr::SOCKET_WRITE,
        nr::VMO_CREATE,
        nr::VMO_READ,
        nr::VMO_GET_SIZE,
        nr::JOB_CREATE,
        nr::JOB_SET_LIMITS,
        nr::PORT_WAIT_MANY,
    ] {
        assert!(
            b.obj(n, [0; 6]).is_none(),
            "{n} is not a call over the handles"
        );
        assert!(
            ledger_call_of(n, None).is_none(),
            "{n} is not a call over the ledger"
        );
    }
    // an unstaged write is not a ledger call; a staged one is
    let st = || {
        Some(Staged {
            data: vec![1],
            handles: Vec::new(),
        })
    };
    assert!(ledger_call_of(nr::SOCKET_WRITE, st()).is_some());
    assert!(ledger_call_of(nr::CHANNEL_WRITE, st()).is_some());
    assert!(ledger_call_of(nr::SOCKET_WRITE, None).is_none());
    assert!(ledger_call_of(nr::CHANNEL_WRITE, None).is_none());
}
