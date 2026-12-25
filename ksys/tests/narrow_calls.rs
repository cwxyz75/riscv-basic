//! T304 (T204): the calls that touch no memory run over a context that holds none. `ObjCtx` carries the handles and the registry, `JobCtx`
//! adds the job ledger; neither has an `Mm`, a `Vmos` or an address space, so these tests build no machine at all: the split is the proof
//! that the kernel may run them without the `VMO` and `FRAME` locks (and the first outside the ledger's gate).
use abi::rights::Rights;
use abi::signals;
use abi::status::Status;
use abi::syscall as nr;
use kcore::handle::HandleTable;
use kcore::job::{JobId, Jobs, Resource};
use ksys::{
    ledger_call, ledger_call_of, obj_call, Faults, JobCtx, LedgerCall, ObjCtx, Reply, Staged,
};

/// The kernel state these calls see: a registry, one process's handles and the ledger. No memory.
struct Bare {
    objs: kcore::ipc::KOwned,
    handles: HandleTable,
    jobs: Jobs,
}

impl Bare {
    fn new() -> Bare {
        Bare {
            objs: ksys::host_kobjs(),
            handles: HandleTable::new(64),
            jobs: Jobs::new(),
        }
    }
    fn obj(&mut self, n: usize, a: [u64; 6]) -> Option<Reply> {
        obj_call(
            n,
            a,
            &mut ObjCtx {
                objs: self.objs.cx(),
                handles: ksys::Handles::exclusive(&mut self.handles),
                job: JobId::ROOT,
                faults: Faults::default(),
                timer: Default::default(),
            },
        )
    }
    fn ledger(&mut self, call: LedgerCall, a: [u64; 6]) -> Reply {
        ledger_call(
            call,
            a,
            &mut JobCtx {
                o: ObjCtx {
                    objs: self.objs.cx(),
                    handles: ksys::Handles::exclusive(&mut self.handles),
                    job: JobId::ROOT,
                    faults: Faults::default(),
                    timer: Default::default(),
                },
                jobs: &mut self.jobs,
                lent: None,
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
    b.obj(nr::OBJECT_SIGNAL, [ev, 0, u64::from(set), 0, 0, 0])
        .unwrap()
        .unwrap();
    let (s, _) = b
        .obj(nr::OBJECT_SIGNALS, [ev, 0, 0, 0, 0, 0])
        .unwrap()
        .unwrap();
    assert_eq!(s.unwrap() as u32 & set, set);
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
    // (AC5: the JOB topic of `object_get_info` copies its record out, so it is not a ledger call: `ksys/tests/info_calls.rs`)
    assert!(ledger_call_of(nr::OBJECT_GET_INFO, None).is_none());
}

#[test]
fn calls_that_copy_memory_are_neither_kind() {
    let mut b = Bare::new();
    for n in [
        nr::CHANNEL_READ,
        nr::CHANNEL_REPLY,
        nr::SOCKET_READ,
        nr::CHANNEL_WRITE,
        nr::SOCKET_WRITE,
        nr::VMO_CREATE,
        nr::VMO_READ,
        nr::OBJECT_GET_INFO,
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
    // a `channel_reply` is a ledger call exactly when its reply was staged (CALL3)
    assert!(ledger_call_of(nr::CHANNEL_REPLY, st()).is_some());
    assert!(ledger_call_of(nr::CHANNEL_REPLY, None).is_none());
}

/// CALL3: a big reply's bytes come in before the call (an unmapped source pointer is never read), the reply is staged in the call's record, and the call it
/// answered is told to the caller (`JobCtx::lent`) for the end of its lend; a reply to a call that is not live is CALLER_GONE, whatever was staged.
#[test]
fn a_staged_reply_is_a_ledger_call_and_names_the_call_it_answered() {
    let mut b = Bare::new();
    let (c0, c1) = b.ledger_n(nr::CHANNEL_CREATE, [0; 6]).unwrap();
    let (caller, server) = (c0.unwrap(), c1.unwrap());
    b.objs.cx().obs_enable().unwrap();
    // (a call's request, queued with its record, and read by the server)
    let start = kcore::observe::CallStart {
        tid: 5,
        call_no: 1,
        rec: None,
        via: kcore::observe::Via {
            table: b.handles.id(),
            handle: caller,
        },
    };
    let id = kcore::ipc::channel_write_from(
        &mut b.objs.cx(),
        &mut b.handles,
        abi::Handle(caller),
        b"ask",
        &[],
        &mut b.jobs,
        Some(start),
    )
    .unwrap();
    let got = kcore::ipc::channel_read_in(
        &mut b.objs.cx(),
        &mut b.handles,
        abi::Handle(server),
        64,
        0,
        &mut b.jobs,
    )
    .unwrap();
    assert_eq!(got.lent.map(|t| t.id), Some(id));
    let nowhere = 0x7000_0000u64;
    let st = |n: usize| Staged {
        data: vec![7; n],
        handles: Vec::new(),
    };
    let call = ledger_call_of(nr::CHANNEL_REPLY, Some(st(4096))).unwrap();
    let mut jobs = Jobs::new();
    let mut ctx = JobCtx {
        o: ObjCtx {
            objs: b.objs.cx(),
            handles: ksys::Handles::exclusive(&mut b.handles),
            job: JobId::ROOT,
            faults: Faults::default(),
            timer: Default::default(),
        },
        jobs: &mut jobs,
        lent: None,
    };
    let r = ledger_call(call, [server, id, nowhere, 4096, 0, 0], &mut ctx);
    assert_eq!(r, Ok((None, None)));
    assert_eq!(
        ctx.lent.map(|t| (t.tid, t.call_no, t.id)),
        Some((5, 1, id)),
        "the call it answered"
    );
    // a second reply to the same call: nobody is waiting for it any more
    ctx.lent = None;
    let call = ledger_call_of(nr::CHANNEL_REPLY, Some(st(4096))).unwrap();
    let r = ledger_call(call, [server, id, nowhere, 4096, 0, 0], &mut ctx);
    assert_eq!(r, Err((Status::CallerGone, None, None)));
    assert!(ctx.lent.is_none());
}
