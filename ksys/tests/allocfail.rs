//! The allocation-failure sweep of the syscall layer (KT9, KERNEL-V1-SPEC 7): each scenario (create an object of each kind, send and receive
//! a message with handles, bind a port, write a VMO, make a job, ...) is run with its N-th allocation made to fail, for N = 1, 2, 3, ... until
//! the scenario completes without reaching the N-th allocation. After each run the call must have succeeded or returned NO_MEMORY, and the
//! state must be as clean as after any other call: the audits of the fuzzer hold, and closing everything leaves nothing alive or charged.
//!
//! Rust's allocation APIs that cannot report failure (`Vec::push`, `Box::new`, `format!`, an infallible `reserve`) abort the process when
//! the allocator returns null. So each (scenario, N) runs in a **child process** (this test binary re-executed with `KALLOC_CHILD`): a
//! child that aborts has found an infallible allocation on that path, and the parent reports the scenario and N. Only allocations made while
//! the scenario's armed region runs are counted (the harness's own are not).
//!
//! `KALLOC_SCENARIO` limits the run to one scenario by name; `KALLOC_MAX` caps N (default 4000).
use abi::syscall as nr;
use failalloc::{arm, disarm, start};
use kcore::hview::Lookup;
use std::sync::atomic::Ordering;

mod common;
use common::*;

#[global_allocator]
static A: failalloc::Failing = failalloc::Failing;

type Reply = ksys::Reply;
/// What a scenario calls to make an armed syscall.
type Go<'a> = &'a mut dyn FnMut(&mut World, usize, [u64; 6]) -> Reply;

/// A scenario: set up unarmed, then make the armed call(s) through `armed`, which returns the replies.
struct Scenario {
    name: &'static str,
    run: fn(&mut World, Go) -> Vec<Reply>,
}

const SAME: u64 = 1 << 31;

fn scenarios() -> Vec<Scenario> {
    vec![
        Scenario {
            name: "channel_create",
            run: |w, go| vec![go(w, nr::CHANNEL_CREATE, [0; 6])],
        },
        Scenario {
            name: "socket_create",
            run: |w, go| vec![go(w, nr::SOCKET_CREATE, [0; 6])],
        },
        Scenario {
            name: "event_create",
            run: |w, go| vec![go(w, nr::EVENT_CREATE, [0; 6])],
        },
        Scenario {
            name: "port_create",
            run: |w, go| vec![go(w, nr::PORT_CREATE, [0; 6])],
        },
        Scenario {
            name: "vmo_create",
            run: |w, go| vec![go(w, nr::VMO_CREATE, [4 * 4096, 0, 0, 0, 0, 0])],
        },
        Scenario {
            name: "handle_duplicate_and_replace",
            run: |w, go| {
                let e = w.ok(nr::EVENT_CREATE, [0; 6]).0.unwrap();
                vec![
                    go(w, nr::HANDLE_DUPLICATE, [e, SAME, 0, 0, 0, 0]),
                    go(w, nr::HANDLE_REPLACE, [e, SAME, 0, 0, 0, 0]),
                ]
            },
        },
        Scenario {
            name: "channel_write_with_a_handle",
            run: |w, go| {
                let (x, _y) = w.pair(nr::CHANNEL_CREATE);
                let e = w.ok(nr::EVENT_CREATE, [0; 6]).0.unwrap();
                w.poke(BASE, b"hello");
                w.poke(BASE + 0x100, &e.to_le_bytes());
                vec![go(w, nr::CHANNEL_WRITE, [x, BASE, 5, BASE + 0x100, 1, 0])]
            },
        },
        Scenario {
            name: "channel_read_with_a_handle",
            run: |w, go| {
                let (x, y) = w.pair(nr::CHANNEL_CREATE);
                let e = w.ok(nr::EVENT_CREATE, [0; 6]).0.unwrap();
                w.poke(BASE, b"hello");
                w.poke(BASE + 0x100, &e.to_le_bytes());
                w.ok(nr::CHANNEL_WRITE, [x, BASE, 5, BASE + 0x100, 1, 0]);
                vec![go(
                    w,
                    nr::CHANNEL_READ,
                    [y, BASE + 0x200, 64, BASE + 0x300, 4, 0],
                )]
            },
        },
        Scenario {
            // (OD161, T285) a big read as the kernel makes it: claimed, copied out to a lazily backed destination, committed; a failure at any
            // step is NO_MEMORY with the message still queued (the same read, made again with memory, succeeds)
            name: "channel_read_big_deferred",
            run: |w, go| {
                let (x, y) = w.pair(nr::CHANNEL_CREATE);
                let e = w.ok(nr::EVENT_CREATE, [0; 6]).0.unwrap();
                let m: Vec<u8> = (0..6000u32).map(|i| i as u8).collect();
                w.poke(BASE, &m);
                w.poke(BASE + 0xF000, &e.to_le_bytes());
                w.ok(nr::CHANNEL_WRITE, [x, BASE, 6000, BASE + 0xF000, 1, 0]);
                w.defer_reads = true;
                vec![go(
                    w,
                    nr::CHANNEL_READ,
                    [y, BASE + 0x3800, 65536, BASE + 0xE000, 4, 0],
                )]
            },
        },
        Scenario {
            name: "socket_read_big_deferred",
            run: |w, go| {
                let (x, y) = w.pair(nr::SOCKET_CREATE);
                let m: Vec<u8> = (0..6000u32).map(|i| i as u8).collect();
                w.poke(BASE, &m);
                w.ok(nr::SOCKET_WRITE, [x, BASE, 6000, 0, 0, 0]);
                w.defer_reads = true;
                vec![go(w, nr::SOCKET_READ, [y, BASE + 0x3800, 6000, 0, 0, 0])]
            },
        },
        Scenario {
            name: "socket_write_and_read",
            run: |w, go| {
                let (x, y) = w.pair(nr::SOCKET_CREATE);
                w.poke(BASE, b"abcdef");
                vec![
                    go(w, nr::SOCKET_WRITE, [x, BASE, 6, 0, 0, 0]),
                    go(w, nr::SOCKET_READ, [y, BASE + 0x400, 8, 0, 0, 0]),
                ]
            },
        },
        // (OQ2) a pair made with RIGHTS: the ring is made before anything is charged, so a failure at any allocation is NO_MEMORY with nothing made or charged
        Scenario {
            name: "socket_create_with_rights",
            run: |w, go| {
                vec![go(
                    w,
                    nr::SOCKET_CREATE,
                    [0, abi::socket_create_flags::RIGHTS, 0, 0, 0, 0],
                )]
            },
        },
        // (OQ2) a write that carries a handle, a read of it with RIGHTS, and a peek that duplicates a record's handle: a failure at any allocation is NO_MEMORY with the handle
        // still the sender's (nothing queued), the record still queued (a read), or nothing made (a peek)
        Scenario {
            name: "socket_write_carrying_a_handle_then_peek_and_read_it",
            run: |w, go| {
                let (x, y) = w.ok(
                    nr::SOCKET_CREATE,
                    [0, abi::socket_create_flags::RIGHTS, 0, 0, 0, 0],
                );
                let (x, y) = (x.unwrap(), y.unwrap());
                let e = w.ok(nr::EVENT_CREATE, [0; 6]).0.unwrap();
                w.poke(BASE + 0x100, b"abc");
                let rec = BASE + 0x4F00;
                let iov = BASE + 0x4F40;
                let mut v = Vec::new();
                v.extend_from_slice(&(BASE + 0x100).to_le_bytes());
                v.extend_from_slice(&3u64.to_le_bytes());
                w.poke(iov, &v);
                let words = |flags: u64| -> Vec<u8> {
                    [1u64, iov, 1, flags]
                        .iter()
                        .flat_map(|x| x.to_le_bytes())
                        .collect()
                };
                w.poke(rec, &words(0));
                let sent = go(w, nr::SOCKET_WRITEV, [x, rec, 32, e, 0, 0]);
                // (the read buffers: one at BASE + 0x2000)
                let mut rv = Vec::new();
                rv.extend_from_slice(&(BASE + 0x2000).to_le_bytes());
                rv.extend_from_slice(&8u64.to_le_bytes());
                w.poke(iov, &rv);
                let mut out = vec![sent];
                w.poke(
                    rec,
                    &words(abi::socket_read_flags::PEEK | abi::socket_read_flags::RIGHTS),
                );
                out.push(go(w, nr::SOCKET_READV, [y, rec, 32, 0, 0, 0]));
                w.poke(rec, &words(abi::socket_read_flags::RIGHTS));
                out.push(go(w, nr::SOCKET_READV, [y, rec, 32, 0, 0, 0]));
                out
            },
        },
        // (OQ2) `channel_read` with PEEK and DUP: the entries are copied into room made before the lock, the duplicates after it
        Scenario {
            name: "channel_read_peek_dup",
            run: |w, go| {
                let (x, y) = w.pair(nr::CHANNEL_CREATE);
                let e = w.ok(nr::EVENT_CREATE, [0; 6]).0.unwrap();
                w.poke(BASE, b"hello");
                w.poke(BASE + 0x100, &e.to_le_bytes());
                w.ok(nr::CHANNEL_WRITE, [x, BASE, 5, BASE + 0x100, 1, 0]);
                let f = abi::channel_read_flags::PEEK | abi::channel_read_flags::DUP;
                vec![go(
                    w,
                    nr::CHANNEL_READ,
                    [y, BASE + 0x200, 64, BASE + 0x300, 4, f],
                )]
            },
        },
        Scenario {
            name: "port_bind_rearm_unbind",
            run: |w, go| {
                let p = w.ok(nr::PORT_CREATE, [0; 6]).0.unwrap();
                let e = w.ok(nr::EVENT_CREATE, [0; 6]).0.unwrap();
                vec![
                    go(w, nr::PORT_BIND, [p, e, 1 << 24, 1, 0, 0]),
                    go(w, nr::PORT_REARM, [p, 1, 0, 0, 0, 0]),
                    go(w, nr::PORT_UNBIND, [p, 1, 0, 0, 0, 0]),
                ]
            },
        },
        Scenario {
            name: "vmo_write_read_commit",
            run: |w, go| {
                let v = w.ok(nr::VMO_CREATE, [4 * 4096, 0, 0, 0, 0, 0]).0.unwrap();
                w.poke(BASE, b"data");
                vec![
                    go(w, nr::VMO_WRITE, [v, 100, BASE, 4, 0, 0]),
                    go(w, nr::VMO_READ, [v, 100, BASE + 0x100, 4, 0, 0]),
                    go(w, nr::VMO_COMMIT, [v, 0, 4 * 4096, 0, 0, 0]),
                ]
            },
        },
        Scenario {
            name: "job_create_set_limits_info",
            run: |w, go| {
                use kcore::ipc::Quota;
                use kcore::job::JobId;
                let jh = {
                    let mut q = Quota::new(&mut w.jobs, kcore::job::Payer::unpoliced(JobId::ROOT));

                    kcore::ipc::job_object_create(
                        &mut w.objs.cx(),
                        &mut w.handles,
                        JobId::ROOT,
                        abi::rights::Rights::JOB,
                        &mut q,
                    )
                    .unwrap()
                    .0
                };
                let limits: Vec<u8> = [u64::MAX; 6].iter().flat_map(|v| v.to_le_bytes()).collect();
                w.poke(BASE, &limits);
                vec![
                    go(w, nr::JOB_CREATE, [jh, BASE, 64, 0, 0, 0]),
                    go(w, nr::JOB_SET_LIMITS, [jh, BASE, 64, 0, 0, 0]),
                ]
            },
        },
        // (a tree's node is allocated only when it splits: the sweep must reach the creates that cross a node boundary, whatever the node size)
        Scenario {
            name: "thirty_vmo_creates",
            run: |w, go| {
                (0..30)
                    .map(|_| go(w, nr::VMO_CREATE, [4096, 0, 0, 0, 0, 0]))
                    .collect()
            },
        },
        Scenario {
            name: "fifty_handle_duplicates",
            run: |w, go| {
                let e = w.ok(nr::EVENT_CREATE, [0; 6]).0.unwrap();
                (0..50)
                    .map(|_| go(w, nr::HANDLE_DUPLICATE, [e, SAME, 0, 0, 0, 0]))
                    .collect()
            },
        },
        Scenario {
            name: "sixty_events_and_ports",
            run: |w, go| {
                (0..60)
                    .map(|i| {
                        go(
                            w,
                            if i % 2 == 0 {
                                nr::EVENT_CREATE
                            } else {
                                nr::PORT_CREATE
                            },
                            [0; 6],
                        )
                    })
                    .collect()
            },
        },
        Scenario {
            name: "closing_thirty_vmo_handles",
            run: |w, go| {
                let vs: Vec<u64> = (0..30)
                    .map(|_| w.ok(nr::VMO_CREATE, [4096, 0, 0, 0, 0, 0]).0.unwrap())
                    .collect();
                vs.iter()
                    .map(|&v| go(w, nr::HANDLE_CLOSE, [v, 0, 0, 0, 0, 0]))
                    .collect()
            },
        },
        Scenario {
            name: "closing_a_channel_holding_vmo_handles",
            run: |w, go| {
                let (x, y) = w.pair(nr::CHANNEL_CREATE);
                for _ in 0..8 {
                    let v = w.ok(nr::VMO_CREATE, [4096, 0, 0, 0, 0, 0]).0.unwrap();
                    w.poke(BASE + 0x100, &v.to_le_bytes());
                    w.ok(nr::CHANNEL_WRITE, [x, BASE, 0, BASE + 0x100, 1, 0]);
                }
                vec![go(w, nr::HANDLE_CLOSE, [y, 0, 0, 0, 0, 0])]
            },
        },
        Scenario {
            name: "a_garbage_cycle_is_swept",
            run: |w, go| {
                // y holds q and q holds y, in their queues: closing x and p leaves only the cycle
                let (x, y) = w.pair(nr::CHANNEL_CREATE);
                let (p, q) = w.pair(nr::CHANNEL_CREATE);
                w.poke(BASE + 0x100, &q.to_le_bytes());
                w.ok(nr::CHANNEL_WRITE, [x, BASE, 0, BASE + 0x100, 1, 0]);
                w.poke(BASE + 0x100, &y.to_le_bytes());
                w.ok(nr::CHANNEL_WRITE, [p, BASE, 0, BASE + 0x100, 1, 0]);
                vec![
                    go(w, nr::HANDLE_CLOSE, [x, 0, 0, 0, 0, 0]),
                    go(w, nr::HANDLE_CLOSE, [p, 0, 0, 0, 0, 0]),
                ]
            },
        },
        Scenario {
            name: "closing_a_channel_with_a_queued_handle",
            run: |w, go| {
                let (x, y) = w.pair(nr::CHANNEL_CREATE);
                let e = w.ok(nr::EVENT_CREATE, [0; 6]).0.unwrap();
                w.poke(BASE + 0x100, &e.to_le_bytes());
                w.ok(nr::CHANNEL_WRITE, [x, BASE, 0, BASE + 0x100, 1, 0]);
                vec![
                    go(w, nr::HANDLE_CLOSE, [y, 0, 0, 0, 0, 0]),
                    go(w, nr::HANDLE_CLOSE, [x, 0, 0, 0, 0, 0]),
                ]
            },
        },
    ]
}

fn dispatch(w: &mut World, n: usize, a: [u64; 6]) -> Reply {
    match ksys::wide_argument_error(n, &a) {
        Some(st) => Err((st, None, None)),
        None => w.call(n, a).expect("a handled call"),
    }
}

/// What the kernel does at the end of every syscall, armed like the call: hand the dead to their cleanup (a VMO's pages, a job's record) and
/// give the emptied vector back, and drain the dirty log.
fn armed_cleanup(w: &mut World) {
    // (T177: the sweep of what nothing can reach runs here too, under the failing allocator: it must give up without freeing anything reachable)
    let mut roots: Vec<kcore::object::ObjId> = Vec::new();
    if roots.try_reserve(w.handles.len() + w.jobs.slots()).is_ok() {
        roots.extend(w.handles.objects());
        // (JBO1: a job object held by its structure reference is a root)
        roots.extend(w.jobs.heads().held_objects_whole_table());
        w.objs.cx().sweep(&roots);
    }
    while let Some(o) = w.objs.cx().take_cleanup() {
        match o {
            kcore::ipc::KObj::Vmo(id, _) => {
                let _ = w.vmos.release(&mut w.mm, &mut w.jobs, id.id);
            }
            kcore::ipc::KObj::Job(j) => {
                assert!(
                    kcore::ipc::job_object_gone(&mut w.objs.cx(), &mut w.jobs, &j).is_none(),
                    "no exception channel in this world (JBO2: the end would be the destroyer's to close)"
                );
            }
            _ => {}
        }
    }
    let n = w.objs.cx().take_notify();
    w.objs.cx().recycle_notify(n);
    // (KLIM1: the collector's unlink of the jobs that died: their slots leave their parents' lists and the parents' uses go)
    w.jobs.unlink_pending(usize::MAX);
}

/// The child: run one scenario with the `n`-th allocation failing (and, in the persistent mode, every one after it) and check what is left.
/// Prints `ALLOCS=<made>` and exits 0 on success.
fn all_names() -> Vec<&'static str> {
    let mut v: Vec<&'static str> = scenarios().iter().map(|s| s.name).collect();
    v.extend(pscenarios().iter().map(|s| s.name));
    v.extend(uscenarios().iter().map(|s| s.name));
    v.extend(iscenarios().iter().map(|s| s.name));
    v
}

fn child(name: &str, n: usize, persist: bool) {
    if nscenarios().iter().any(|s| s.name == name) {
        return nchild(name, n, persist);
    }
    if nuscenarios().iter().any(|s| s.name == name) {
        return nuchild(name, n, persist);
    }
    if pscenarios().iter().any(|s| s.name == name) {
        return pchild(name, n, persist);
    }
    if uscenarios().iter().any(|s| s.name == name) {
        return uchild(name, n, persist);
    }
    if iscenarios().iter().any(|s| s.name == name) {
        return ichild(name, n, persist);
    }
    let sc = scenarios()
        .into_iter()
        .find(|s| s.name == name)
        .expect("scenario");
    let mut w = world();
    failalloc::set_persist(persist);
    let mut made = 0;
    start(n);
    let mut go = |w: &mut World, nr: usize, a: [u64; 6]| -> Reply {
        arm();
        let r = dispatch(w, nr, a);
        armed_cleanup(w);
        let this = disarm() - made;
        // the call during which the failing allocation was reached must say NO_MEMORY (a later call may fail for what the failure left undone:
        // a read of a write that did not happen), and must have lost nothing: the same call made again, with memory, succeeds
        if made < n && n <= made + this {
            if let Err((st, _, _)) = &r {
                assert_eq!(*st, abi::status::Status::NoMemory, "scenario {name}, failing allocation {n}: the call returned {st:?}, not NO_MEMORY");
                made += this;
                let was = failalloc::set_persist(false);
                let again = dispatch(w, nr, a);
                failalloc::set_persist(was);
                assert!(again.is_ok(), "scenario {name}, failing allocation {n}: after NO_MEMORY the same call, with memory, returned {again:?}: work was lost (call {nr} {a:?}, {} handles, room {})", w.handles.len(), w.handles.room());
                return r;
            }
        }
        made += this;
        r
    };
    let _ = (sc.run)(&mut w, &mut go);
    failalloc::set_persist(false);
    cleanup(&mut w);
    audit(&mut w).unwrap_or_else(|e| panic!("scenario {name}, failing allocation {n}: {e}"));
    baseline(&mut w).unwrap_or_else(|e| panic!("scenario {name}, failing allocation {n}: {e}"));
    failalloc::report_count();
}

#[test]
fn child_entry() {
    // (run by the parent below with KALLOC_CHILD=name:n; a plain `cargo test` skips it)
    if let Some(c) = failalloc::child_spec() {
        child(&c.name, c.n, c.persist);
    }
}

#[test]
fn every_failing_allocation_is_reported_as_no_memory_and_leaves_the_state_clean() {
    // (the persistent mode, where every allocation from the N-th on fails, doubles the run: it is the overnight target's, `KALLOC_PERSIST=1`)
    let report = failalloc::Runner::from_env("child_entry")
        .site_crates(&["kcore::", "ksys::"])
        .run(&all_names());
    for s in &report.summary {
        eprintln!("{s}");
    }
    assert!(
        report.findings.is_empty(),
        "{} failing allocations:\n{}",
        report.findings.len(),
        report.findings.join("\n")
    );
}

// ---- the process-table calls (T177): a world with two processes, as `proc_calls.rs` has ----

struct Tlb;
impl ksys::Machine for Tlb {
    fn shootdown_batch(
        &mut self,
        cell: &klock::aslock::AsCell,
        _batch: &kcore::unmapbatch::UnmapBatch,
        _remote: bool,
    ) -> usize {
        // (no allocation, as the kernel's `smp::flush_space`: this path cannot fail, KT9)
        let ran = cell.ran_on().after_change();
        (0..cell.ran_on().harts()).filter(|&h| ran(h)).count()
    }
    fn icache_sync(&mut self, _pages: u64) {}
    fn random_below(&mut self, _n: u64) -> u64 {
        0
    }
    fn thread_cpu_ns(&self, tid: kcore::sched::Tid) -> u64 {
        tid * 1000
    }
}

struct PW {
    objs: kcore::ipc::KOwned,
    procs: ksys::ProcTable,
    mm: kcore::Mm<FakeMem>,
    vmos: kcore::aspace::Vmos,
    jobs: kcore::job::Jobs,
}

fn pprocess(
    mm: &mut kcore::Mm<FakeMem>,
    kernel: &kcore::pagetable::PageTable,
    pid: u64,
) -> ksys::Process {
    let mut space = kcore::aspace::AddressSpace::new(
        kcore::pagetable::PageTable::new_with_kernel_half(mm, kernel).unwrap(),
    );
    space.set_owner_fresh(pid);
    ksys::Process::new(
        ksys::ProcParts {
            aspace: std::sync::Arc::new(klock::aslock::AsCell::new(pid, space)),
            handles: kcore::fbox::FBox::try_new(klock::htcell::HtCell::standalone(0, 64))
                .expect("a handle table"),
            job: kcore::job::JobId::ROOT,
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

fn pworld() -> PW {
    let mut mm = kcore::Mm {
        db: kcore::frame::FrameDb::new(3000, 400),
        mem: FakeMem::default(),
    };
    let kernel = kcore::pagetable::PageTable::new(&mut mm).unwrap();
    let procs = ksys::ProcTable::new();
    ksys::put_process(&procs, 1, pprocess(&mut mm, &kernel, 1));
    ksys::put_process(&procs, 2, pprocess(&mut mm, &kernel, 2));
    PW {
        objs: ksys::host_kobjs(),
        procs,
        mm,
        vmos: kcore::aspace::Vmos::new(),
        jobs: {
            // (the heads made in setup: no call under test may be the one that allocates them)
            let j = kcore::job::Jobs::new();
            let _ = j.heads_shared();
            j
        },
    }
}

impl PW {
    fn quota(jobs: &mut kcore::job::Jobs) -> kcore::ipc::Quota<'_> {
        kcore::ipc::Quota::new(jobs, kcore::job::Payer::unpoliced(kcore::job::JobId::ROOT))
    }
    /// A handle in process 1 to process 2, and one to a fresh VMO of `pages` pages.
    fn handles(&mut self, pages: u64) -> (u64, u64) {
        let p = self.procs.get(&1).unwrap();
        let (ph, _) = kcore::ipc::process_object_create_in(
            &mut self.objs.cx(),
            p.handles.held_mut(),
            2,
            false,
            &mut Self::quota(&mut self.jobs),
        )
        .unwrap();
        let id = self
            .vmos
            .create_in(
                &mut self.jobs,
                pages,
                kcore::job::JobId::ROOT,
                self.vmos.host_uids(1),
            )
            .unwrap();
        let vh = kcore::ipc::vmo_object_create_in(
            &mut self.objs.cx(),
            p.handles.held_mut(),
            id,
            &mut Self::quota(&mut self.jobs),
        )
        .unwrap();
        (ph.0, vh.0)
    }
    fn call(&mut self, n: usize, a: [u64; 6]) -> Reply {
        let mut tlb = Tlb;
        // (the world's two processes: every space, held without an allocation, as the kernel's boot-time scratch does)
        let mut c = ksys::PCtx {
            spaces: &mut ksys::Spaces::pair(&self.procs, 1, 2),
            objs: self.objs.cx(),
            procs: &mut self.procs,
            me: 1,
            mem: &mut kcore::vmofam::Single::new(&mut self.mm, &mut self.vmos, &mut self.jobs),
            machine: &mut tlb,
        };
        ksys::proc_call(n, a, &mut c).expect("a handled call")
    }
    /// What the kernel does at the end of every syscall, armed like the call: hand the dead to their cleanup.
    fn cleanup(&mut self) {
        for _ in 0..3 {
            let mut any = false;
            while let Some(o) = self.objs.cx().take_cleanup() {
                any = true;
                match o {
                    kcore::ipc::KObj::Vmo(id, _) => {
                        let _ = self.vmos.release(&mut self.mm, &mut self.jobs, id.id);
                    }
                    kcore::ipc::KObj::Job(j) => {
                        assert!(
                    kcore::ipc::job_object_gone(&mut self.objs.cx(), &mut self.jobs, &j).is_none(),
                    "no exception channel in this world (JBO2: the end would be the destroyer's to close)"
                );
                    }
                    _ => {}
                }
            }
            if !any {
                break;
            }
        }
        let n = self.objs.cx().take_notify();
        self.objs.cx().recycle_notify(n);
    }
}

type PGo<'a> = &'a mut dyn FnMut(&mut PW, usize, [u64; 6]) -> Reply;

struct PScenario {
    name: &'static str,
    run: fn(&mut PW, PGo),
}

const VA: u64 = 0x40_0000;
const RWX: u64 = 3;

fn pscenarios() -> Vec<PScenario> {
    vec![
        PScenario {
            name: "process_map",
            run: |w, go| {
                let (ph, v) = w.handles(4);
                let _ = go(w, nr::PROCESS_MAP, [ph, v, VA, 0, 4 * 4096, RWX]);
            },
        },
        PScenario {
            name: "process_map_unmap_protect",
            run: |w, go| {
                let (ph, v) = w.handles(4);
                let _ = go(w, nr::PROCESS_MAP, [ph, v, VA, 0, 4 * 4096, RWX]);
                let _ = go(w, nr::PROCESS_PROTECT, [ph, VA, 4096, 1, 0, 0]);
                let _ = go(w, nr::PROCESS_UNMAP, [ph, VA, 4 * 4096, 0, 0, 0]);
            },
        },
        PScenario {
            // T306: a REPLACE over part of a mapping (split, swap, the old VMO kept by its other half), then over a hole (nothing to swap)
            name: "process_map_replace",
            run: |w, go| {
                let (ph, v) = w.handles(4);
                let (_, n) = w.handles(4);
                w.call(nr::PROCESS_MAP, [ph, v, VA, 0, 4 * 4096, RWX])
                    .unwrap();
                let _ = go(
                    w,
                    nr::PROCESS_MAP,
                    [ph, n, VA + 4096, 0, 2 * 4096, 3 | abi::map_flags::REPLACE],
                );
                let _ = go(
                    w,
                    nr::PROCESS_MAP,
                    [ph, n, VA + 8 * 4096, 0, 4 * 4096, abi::map_flags::REPLACE],
                );
            },
        },
        PScenario {
            // T315 (OD235 (5)): the table of process 1 (events with and without DUPLICATE, a process handle, a VMO) cloned into process 2's empty one:
            // the plan, the free list and the charge are made in turn to fail, and after each NO_MEMORY the same call finds the target still empty
            name: "process_clone_handles",
            run: |w, go| {
                let (ph, _v) = w.handles(2);
                let nodup = abi::rights::Rights(
                    abi::rights::Rights::EVENT.0 & !abi::rights::Rights::DUPLICATE.0,
                );
                let p = w.procs.get(&1).unwrap();
                let (h1, _) = kcore::ipc::process_object_create_in(
                    &mut w.objs.cx(),
                    p.handles.held_mut(),
                    1,
                    false,
                    &mut PW::quota(&mut w.jobs),
                )
                .unwrap();
                for i in 0..6 {
                    let e =
                        kcore::ipc::event_create(&mut w.objs.cx(), p.handles.held_mut()).unwrap();
                    if i % 3 == 0 {
                        let _ = p
                            .handles
                            .held_mut()
                            .replace(&mut w.objs.cx(), e, nodup)
                            .unwrap();
                    }
                }
                let _ = go(w, nr::PROCESS_CLONE_HANDLES, [h1.0, ph, 0, 0, 0, 0]);
            },
        },
        PScenario {
            // KLIM5 (OD407 (5)): a table of more than one step of room (`CLONE_RESERVE` slots), so that an allocation fails in the first step, in the second, and
            // in a slice's push (which must have its room): after each NO_MEMORY the table is empty and unmarked (the scenario runs the call once per armed allocation: it does not retry)
            name: "process_clone_handles_in_steps",
            run: |w, go| {
                for pid in [1, 2] {
                    w.procs.get_mut(&pid).unwrap().handles = kcore::fbox::FBox::try_new(
                        klock::htcell::HtCell::standalone(0, kcore::handle::MAX_SLOTS),
                    )
                    .expect("a handle table");
                }
                let (ph, _v) = w.handles(2);
                let p = w.procs.get(&1).unwrap();
                let (h1, _) = kcore::ipc::process_object_create_in(
                    &mut w.objs.cx(),
                    p.handles.held_mut(),
                    1,
                    false,
                    &mut PW::quota(&mut w.jobs),
                )
                .unwrap();
                let e = kcore::ipc::event_create(&mut w.objs.cx(), p.handles.held_mut()).unwrap();
                while p.handles.held_ref().slot_count() < kcore::handle::CLONE_RESERVE + 100 {
                    p.handles
                        .held_mut()
                        .duplicate(&mut w.objs.cx(), e, abi::rights::Rights::SAME)
                        .unwrap();
                }
                let _ = go(w, nr::PROCESS_CLONE_HANDLES, [h1.0, ph, 0, 0, 0, 0]);
            },
        },
        PScenario {
            name: "process_map_info",
            run: |w, go| {
                let (ph, v) = w.handles(2);
                w.call(nr::PROCESS_MAP, [ph, v, VA, 0, 2 * 4096, RWX])
                    .unwrap();
                let _ = go(w, nr::PROCESS_MAP_INFO, [ph, BASE_OUT, 4, 0, 0, 0]);
            },
        },
        // (OF6: the name is copied in from the caller's own mapped buffer (a vector), and a VMO's name takes a cell of its own: NO_MEMORY if either is refused, and the
        // old name stays; the process's name is in its record and takes nothing)
        PScenario {
            name: "object_set_name",
            run: |w, go| {
                let (ph, v) = w.handles(2);
                let me = {
                    let p = w.procs.get(&1).unwrap();
                    kcore::ipc::process_object_create_in(
                        &mut w.objs.cx(),
                        p.handles.held_mut(),
                        1,
                        false,
                        &mut PW::quota(&mut w.jobs),
                    )
                    .unwrap()
                    .0
                     .0
                };
                w.call(nr::PROCESS_MAP, [me, v, VA, 0, 2 * 4096, RWX])
                    .unwrap();
                {
                    let aspace = w.procs.get(&1).unwrap().aspace.clone();
                    kcore::usercopy::copy_to_user(
                        aspace.held_mut(),
                        &mut w.mm,
                        &mut w.vmos,
                        &mut w.jobs,
                        VA,
                        b"a vmo name",
                    )
                    .unwrap();
                }
                let _ = go(w, nr::OBJECT_SET_NAME, [v, VA, 10, 0, 0, 0]);
                let _ = go(w, nr::OBJECT_SET_NAME, [ph, VA, 10, 0, 0, 0]);
                // (replacing a name in place takes no new cell; the empty name frees it)
                let _ = go(w, nr::OBJECT_SET_NAME, [v, VA, 4, 0, 0, 0]);
                let _ = go(w, nr::OBJECT_SET_NAME, [v, VA, 0, 0, 0, 0]);
            },
        },
        // (AC5: the record is built in place, and its copy to the caller's own mapped buffer reserves its page list: NO_MEMORY if refused)
        PScenario {
            name: "object_get_info",
            run: |w, go| {
                let (ph, v) = w.handles(2);
                let me = {
                    let p = w.procs.get(&1).unwrap();
                    kcore::ipc::process_object_create_in(
                        &mut w.objs.cx(),
                        p.handles.held_mut(),
                        1,
                        false,
                        &mut PW::quota(&mut w.jobs),
                    )
                    .unwrap()
                    .0
                     .0
                };
                w.call(nr::PROCESS_MAP, [me, v, VA, 0, 2 * 4096, RWX])
                    .unwrap();
                let _ = go(
                    w,
                    nr::OBJECT_GET_INFO,
                    [ph, abi::info::PROCESS, VA + 4090, 24, 0, 0],
                );
                let _ = go(w, nr::OBJECT_GET_INFO, [0, abi::info::THREAD, VA, 56, 0, 0]);
                let _ = go(w, nr::OBJECT_GET_INFO, [v, abi::info::VMO, VA, 24, 0, 0]);
            },
        },
    ]
}

/// (an address the call would write to; the scenarios that use it are not required to succeed, only to say NO_MEMORY or succeed)
const BASE_OUT: u64 = 0x1_0000;

fn pchild(name: &str, n: usize, persist: bool) {
    let sc = pscenarios()
        .into_iter()
        .find(|s| s.name == name)
        .expect("scenario");
    let mut w = pworld();
    failalloc::set_persist(persist);
    let mut made = 0;
    start(n);
    let mut go = |w: &mut PW, nr: usize, a: [u64; 6]| -> Reply {
        arm();
        let r = match ksys::wide_argument_error(nr, &a) {
            Some(st) => Err((st, None, None)),
            None => w.call(nr, a),
        };
        w.cleanup();
        let this = disarm() - made;
        if made < n && n <= made + this {
            if let Err((st, _, _)) = &r {
                // (a bad argument of the scenario itself is its own status; only the call that hit the failure must say NO_MEMORY)
                assert!(
                    matches!(*st, abi::status::Status::NoMemory),
                    "scenario {name}, failing allocation {n}: the call returned {st:?}, not NO_MEMORY"
                );
                made += this;
                let was = failalloc::set_persist(false);
                let again = w.call(nr, a);
                w.cleanup();
                failalloc::set_persist(was);
                assert!(
                    again.is_ok(),
                    "scenario {name}, failing allocation {n}: after NO_MEMORY the same call, with memory, returned {again:?}: work was lost (call {nr} {a:?})"
                );
                return r;
            }
        }
        made += this;
        r
    };
    (sc.run)(&mut w, &mut go);
    failalloc::set_persist(false);
    // everything closed: nothing alive, nothing charged
    for p in w.procs.values() {
        p.handles.held_mut().drain(&mut w.objs.cx());
    }
    w.cleanup();
    w.objs.cx().sweep(&[]);
    w.cleanup();
    assert_eq!(
        w.objs.live(),
        0,
        "scenario {name}, failing allocation {n}: objects alive after every handle was closed"
    );
    for r in [
        kcore::job::Resource::Objects,
        kcore::job::Resource::IpcBytes,
    ] {
        let used = w
            .jobs
            .usage(kcore::job::JobId::ROOT)
            .map_or(0, |u| u.get(r));
        assert_eq!(
            used, 0,
            "scenario {name}, failing allocation {n}: the root job still holds {used} of {r:?}"
        );
    }
    failalloc::report_count();
}

// ---- process_start and thread_spawn (T177): the calls that take a `UserState` ----

const CODE: u64 = 0x40_0000;
const REC: u64 = 0x50_0000;

struct UW {
    us: ksys::UserState,
    mm: kcore::Mm<FakeMem>,
    vmos: kcore::aspace::Vmos,
    jobs: kcore::job::Jobs,
    /// A handle in process 1 to process 2, with every right.
    ph: u64,
}

/// Process 1 is the caller (a record page at `REC`), process 2 the target (code and data at `CODE`), `Created` or `Running`.
fn uworld(created: bool) -> UW {
    use kcore::pagetable::{PageTable, Perms};
    let mut mm = kcore::Mm {
        db: kcore::frame::FrameDb::new(3000, 400),
        mem: FakeMem::default(),
    };
    let kernel = PageTable::new(&mut mm).unwrap();
    let mut us = ksys::UserState::new();
    ksys::put_process(&us.shared.procs, 1, pprocess(&mut mm, &kernel, 1));
    ksys::put_process(&us.shared.procs, 2, pprocess(&mut mm, &kernel, 2));
    let mut vmos = kcore::aspace::Vmos::new();
    let mut jobs = kcore::job::Jobs::new();
    // (the state's job heads are the ledger's, as the kernel shares them: delivery reads them with no lock, JBO2)
    us.job_heads = jobs.heads_shared().clone();
    for pid in [1, 2] {
        jobs.reserve_member(kcore::job::JobId::ROOT).unwrap();
        jobs.add_member(kcore::job::JobId::ROOT, pid);
    }
    for (pid, at, perms) in [
        (2, CODE, Perms::RX.user()),
        (2, CODE + 0x10_000, Perms::RW.user()),
        (1, REC, Perms::RW.user()),
    ] {
        let v = vmos.create(&mut jobs, 1).id;
        let vr_v = vmos.vr(v);
        us.shared
            .procs
            .get(&pid)
            .unwrap()
            .aspace
            .held_mut()
            .map_region(&mut vmos, at, 1, vr_v, 0, perms)
            .unwrap();
    }
    let p = us.shared.procs.get(&1).unwrap();
    let (h, _) = kcore::ipc::process_object_create_in(
        &mut kcore::ipc::Kobjs::new(&us.shared.reg, &mut us.sec),
        p.handles.held_mut(),
        2,
        false,
        &mut kcore::ipc::Quota::new(
            &mut jobs,
            kcore::job::Payer::unpoliced(kcore::job::JobId::ROOT),
        ),
    )
    .unwrap();
    if created {
        us.shared
            .procs
            .get(&2)
            .unwrap()
            .aspace
            .life()
            .force(kcore::procstate::CREATED, None, None);
    }
    UW {
        us,
        mm,
        vmos,
        jobs,
        ph: h.0,
    }
}

impl UW {
    fn cleanup(&mut self) {
        for _ in 0..3 {
            let mut any = false;
            while let Some(o) = self.us.objs().take_cleanup() {
                any = true;
                match o {
                    kcore::ipc::KObj::Vmo(id, _) => {
                        let _ = self.vmos.release(&mut self.mm, &mut self.jobs, id.id);
                    }
                    kcore::ipc::KObj::Job(j) => {
                        ksys::job_object_destroyed(&mut self.us, &mut self.jobs, &j)
                    }
                    // (AVR2: a read request's last handle went; its destruction is the close of AR1, which frees the record and credits the job)
                    kcore::ipc::KObj::ReadRequest(r) => {
                        let mut env = ksys::pager::HostEnv::new(&self.us, &self.jobs);
                        ksys::aread::close(&mut env, r.addr);
                    }
                    _ => {}
                }
            }
            if !any {
                break;
            }
        }
        // (a thread's own section has no spare answer: its wakes go on its chain)
        if !self.us.sec.own_of_thread() {
            let n = self.us.objs().take_notify();
            self.us.objs().recycle_notify(n);
        }
    }
    /// A channel end in process 1 (both ends its own).
    fn channel(&mut self) -> u64 {
        let p = self.us.shared.procs.get(&1).unwrap();
        kcore::ipc::channel_create_in(
            &mut kcore::ipc::Kobjs::new(&self.us.shared.reg, &mut self.us.sec),
            p.handles.held_mut(),
            &mut PW::quota(&mut self.jobs),
        )
        .unwrap()
        .0
         .0
    }
    fn record(&mut self, rec: &[u64]) {
        let bytes: Vec<u8> = rec.iter().flat_map(|v| v.to_le_bytes()).collect();
        let p = self.us.shared.procs.get(&1).unwrap();
        kcore::usercopy::copy_to_user(
            p.aspace.held_mut(),
            &mut self.mm,
            &mut self.vmos,
            &mut self.jobs,
            REC,
            &bytes,
        )
        .unwrap();
    }
}

/// The armed call, given what the setup made (a channel end's handle number).
type UCall = fn(&mut UW, u64) -> Result<(), abi::status::Status>;

struct UScenario {
    name: &'static str,
    created: bool,
    /// Unarmed setup: the call and what it needs.
    setup: fn(&mut UW) -> (UCall, u64),
    /// What the call may do when an allocation fails.
    class: Class,
    /// Unarmed, after the call: what the kernel would do at the end (a thread ends, a kernel channel end closes), so every object goes.
    teardown: fn(&mut UW),
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Class {
    /// Reportable: an allocation that fails makes the call say NO_MEMORY, and the same call made again succeeds.
    R,
    /// Class N (T257): the call makes no allocation at all, so it succeeds with every allocation failing.
    N,
    /// Class N with best-effort work after it (an exception's room made whole again): it succeeds whichever of its allocations fails, and they
    /// are fallible (a failure aborts nothing).
    Best,
}

/// The kernel's half of an exception setup undone: thread `tid` ends (its room goes) and process 2's kernel end of its exception channel closes.
fn exc_teardown(w: &mut UW, tid: kcore::sched::Tid) {
    w.us.unregister_thread(tid, &mut w.jobs);
    if let Some(h) = w.us.shared.procs.get(&2).unwrap().lock().exc_channel.take() {
        let _ = w.us.shared.ktable.lock().close(
            &mut kcore::ipc::Kobjs::new(&w.us.shared.reg, &mut w.us.sec),
            h,
        );
    }
}

fn uscenarios() -> Vec<UScenario> {
    vec![
        UScenario {
            name: "process_start",
            created: true,
            setup: |w| {
                let bh = w.channel();
                w.record(&[CODE, CODE + 0x10_000, bh, 99, 0]);
                (
                    |w, bh| {
                        let _ = bh;
                        let a = [w.ph, REC, abi::start_record::BYTES as u64, 0, 0, 0];
                        ksys::process_start_sections(
                            &mut w.us,
                            &mut kcore::vmofam::Single::new(&mut w.mm, &mut w.vmos, &mut w.jobs),
                            &mut ksys::NoMap,
                            1,
                            a,
                        )
                        .map(|_| ())
                    },
                    bh,
                )
            },
            class: Class::R,
            teardown: |_| {},
        },
        // OD238: the start of a process whose table already holds a handle (a clone's): no bootstrap, nothing inserted
        UScenario {
            name: "process_start_no_bootstrap",
            created: true,
            setup: |w| {
                let t = w.us.shared.procs.get(&2).unwrap();
                kcore::ipc::event_create(
                    &mut kcore::ipc::Kobjs::new(&w.us.shared.reg, &mut w.us.sec),
                    t.handles.held_mut(),
                )
                .unwrap();
                w.record(&[
                    CODE,
                    CODE + 0x10_000,
                    0,
                    99,
                    abi::start_features::NO_BOOTSTRAP,
                ]);
                (
                    |w, _| {
                        let a = [w.ph, REC, abi::start_record::BYTES as u64, 0, 0, 0];
                        ksys::process_start_sections(
                            &mut w.us,
                            &mut kcore::vmofam::Single::new(&mut w.mm, &mut w.vmos, &mut w.jobs),
                            &mut ksys::NoMap,
                            1,
                            a,
                        )
                        .map(|_| ())
                    },
                    0,
                )
            },
            class: Class::R,
            teardown: |_| {},
        },
        // admission is the one place a wait may fail; registering, forgetting and retiring after it allocate nothing (an allocation there aborts)
        UScenario {
            name: "wait_admit_then_register_and_retire",
            created: false,
            setup: |w| {
                let e = w.channel();
                let _ = e;
                (
                    |w, _| {
                        let obj = w.us.procs[&1].handles.held_ref().objects().next().unwrap();
                        use kcore::observe::{ObsKind, Via};
                        let nomem = |_| abi::status::Status::NoMemory;
                        let r = (|| {
                            w.us.objs().obs_admit(7).map_err(nomem)?;
                            w.us.objs()
                                .obs_register(7, obj, ObsKind::Mask(1), Via::NONE)
                                .map_err(nomem)?;
                            w.us.objs().obs_forget(7);
                            w.us.objs()
                                .obs_register(7, obj, ObsKind::Poller(1), Via::NONE)
                                .map_err(nomem)?;
                            w.us.objs().obs_forget(7);
                            w.us.objs()
                                .obs_register(7, obj, ObsKind::Call(3), Via::NONE)
                                .map_err(nomem)?;
                            w.us.objs().obs_forget(7);
                            Ok(())
                        })();
                        w.us.objs().obs_retire(7);
                        r?;
                        Ok(())
                    },
                    0,
                )
            },
            class: Class::R,
            teardown: |_| {},
        },
        UScenario {
            name: "thread_spawn",
            created: false,
            setup: |w| {
                w.record(&[CODE, 7, 0x1234, 0, 0, 0, 0]);
                (
                    |w, _| {
                        let a = [w.ph, REC, 56, 0, 0, 0];
                        ksys::thread_spawn_sections(
                            &mut w.us,
                            &mut kcore::vmofam::Single::new(&mut w.mm, &mut w.vmos, &mut w.jobs),
                            1,
                            10,
                            a,
                        )
                        .map(|_| ())
                    },
                    0,
                )
            },
            class: Class::R,
            teardown: |_| {},
        },
        // T257: a thread spawned into a process an exception channel covers gets its exception room in the call: a room that cannot be made is
        // NO_MEMORY with nothing changed (the spawner registers what the call made, as the kernel does)
        UScenario {
            name: "thread_spawn_covered",
            created: false,
            setup: |w| {
                w.record(&[CODE, 7, 0x1234, 0, 0, 0, 0]);
                let _ = exception_channel_on(w, false);
                (
                    |w, _| {
                        let a = [w.ph, REC, 56, 0, 0, 0];
                        let mut sp = ksys::thread_spawn_sections(
                            &mut w.us,
                            &mut kcore::vmofam::Single::new(&mut w.mm, &mut w.vmos, &mut w.jobs),
                            1,
                            10,
                            a,
                        )?;
                        ksys::thread_registered_by_spawner(&mut w.us, 50, &mut sp);
                        Ok(())
                    },
                    0,
                )
            },
            class: Class::R,
            teardown: |w| {
                let covered =
                    w.us.with_thread(50, |t| t.exc_room.is_some())
                        .unwrap_or(false);
                assert!(covered, "the spawned thread has its room");
                exc_teardown(w, 50);
            },
        },
        // T257, OD155 (4): a fault is delivered with nothing allocated (the thread's room, made when it was covered, has the object, the buffers
        // and the queue's room), and the thread stops
        UScenario {
            name: "exception_delivered",
            created: false,
            setup: |w| {
                w.us.add_thread(5, 2, None).unwrap();
                let ch = exception_channel_on(w, false);
                (deliver_once, ch)
            },
            class: Class::N,
            teardown: |w| exc_teardown(w, 5),
        },
        // the same through the job's channel: the process has none, so the level of its job takes it
        UScenario {
            name: "exception_delivered_to_the_job",
            created: false,
            setup: |w| {
                w.us.add_thread(5, 2, None).unwrap();
                let ch = exception_channel_on(w, true);
                (deliver_once, ch)
            },
            class: Class::N,
            teardown: |w| {
                exc_teardown(w, 5);
                ksys::exception::reap_closed_job_channels(&mut w.us, &mut w.jobs);
            },
        },
        // RETRY: the thread is released (nothing allocated) and its room made whole again, best effort
        UScenario {
            name: "exception_resume_retry",
            created: false,
            setup: |w| {
                let eh = delivered(w);
                (
                    |w, eh| {
                        ksys::exception::exception_resume(
                            &mut w.us,
                            &mut w.jobs,
                            1,
                            eh,
                            abi::exception::RETRY,
                        )
                        .map(|_| ())
                    },
                    eh,
                )
            },
            class: Class::Best,
            teardown: |w| exc_teardown(w, 5),
        },
        // NEXT with no level left: the process is to end (the kernel then kills it, as the kill scenario does)
        UScenario {
            name: "exception_resume_next",
            created: false,
            setup: |w| {
                let eh = delivered(w);
                (
                    |w, eh| {
                        let r = ksys::exception::exception_resume(
                            &mut w.us,
                            &mut w.jobs,
                            1,
                            eh,
                            abi::exception::NEXT,
                        )?;
                        match r {
                            ksys::exception::Resolved::Kill { pid: 2, .. } => Ok(()),
                            _ => Err(abi::status::Status::BadState),
                        }
                    },
                    eh,
                )
            },
            class: Class::Best,
            teardown: |w| exc_teardown(w, 5),
        },
        // NEXT from the process's channel to its job's (OD155: a failure to deliver for want of memory cannot happen): the room made when the
        // second level covered the thread has the next level's object and buffers, so the job's channel takes it whichever refill fails
        UScenario {
            name: "exception_resume_next_to_the_job",
            created: false,
            setup: |w| {
                let eh = delivered_with_the_job(w);
                (
                    |w, eh| {
                        let r = ksys::exception::exception_resume(
                            &mut w.us,
                            &mut w.jobs,
                            1,
                            eh,
                            abi::exception::NEXT,
                        )?;
                        match r {
                            ksys::exception::Resolved::Passed => Ok(()),
                            _ => Err(abi::status::Status::BadState),
                        }
                    },
                    eh,
                )
            },
            class: Class::Best,
            teardown: |w| {
                exc_teardown(w, 5);
                ksys::exception::reap_closed_job_channels(&mut w.us, &mut w.jobs);
            },
        },
        // the last handle to an exception goes without a decision (the kernel's `exception_gone` from the dead-object cleanup)
        UScenario {
            name: "exception_gone",
            created: false,
            setup: |w| {
                let eh = delivered(w);
                let p = w.us.shared.procs.get(&1).unwrap();
                let obj = p.handles.held_ref().get(abi::Handle(eh)).unwrap().obj;
                let e = match kcore::ipc::Kobjs::new(&w.us.shared.reg, &mut w.us.sec).with_obj(
                    obj,
                    |o| match o {
                        kcore::ipc::KObj::Exception(e) => Some(e.clone()),
                        _ => None,
                    },
                ) {
                    Some(Some(e)) => e,
                    _ => panic!("an exception"),
                };
                let _ = p.handles.held_mut().close(
                    &mut kcore::ipc::Kobjs::new(&w.us.shared.reg, &mut w.us.sec),
                    abi::Handle(eh),
                );
                GONE.with(|g| *g.borrow_mut() = Some(e));
                (
                    |w, _| {
                        let e = GONE.with(|g| g.borrow_mut().take()).unwrap();
                        ksys::exception::exception_gone(&mut w.us, &mut w.jobs, &e)
                            .map(|_| ())
                            .ok_or(abi::status::Status::BadState)
                    },
                    0,
                )
            },
            class: Class::Best,
            teardown: |w| exc_teardown(w, 5),
        },
        // T417: a covered thread with a binding on it ends: its room's handle to it goes, which is nobody's to bind through, so no note is made of it
        // (the section has no room for one and none can be had)
        UScenario {
            name: "covered_thread_with_a_binding_ends",
            created: false,
            setup: |w| {
                w.us.add_thread(5, 2, None).unwrap();
                let ch = exception_channel_on(w, false);
                deliver_once(w, 0).unwrap();
                let p = w.us.shared.procs.get(&1).unwrap();
                let mut objs = kcore::ipc::Kobjs::new(&w.us.shared.reg, &mut w.us.sec);
                let r = kcore::ipc::channel_read_in(
                    &mut objs,
                    p.handles.held_mut(),
                    abi::Handle(ch),
                    64,
                    4,
                    &mut w.jobs,
                )
                .unwrap();
                let th = r.handles[0];
                let port = kcore::ipc::port_create_in(
                    &mut objs,
                    p.handles.held_mut(),
                    &mut kcore::ipc::Quota::new(
                        &mut w.jobs,
                        kcore::job::Payer::unpoliced(kcore::job::JobId::ROOT),
                    ),
                )
                .unwrap();
                kcore::ipc::port_bind_flags_in(
                    &mut objs,
                    p.handles.held_mut(),
                    port,
                    th,
                    abi::signals::TERMINATED.into(),
                    1,
                    0,
                    &mut w.jobs,
                )
                .unwrap();
                // (as a thread's own section of a kernel call that could be given no room: what it holds goes back)
                let _ = w.us.sec.answer().take_gone();
                (
                    |w, _| {
                        w.us.unregister_thread(5, &mut w.jobs)
                            .map(|_| ())
                            .ok_or(abi::status::Status::BadState)
                    },
                    0,
                )
            },
            class: Class::Best,
            teardown: |w| {
                if let Some(h) = w.us.shared.procs.get(&2).unwrap().lock().exc_channel.take() {
                    let _ = w.us.shared.ktable.lock().close(
                        &mut kcore::ipc::Kobjs::new(&w.us.shared.reg, &mut w.us.sec),
                        h,
                    );
                }
            },
        },
        // `thread_resume` of a suspended thread allocates nothing
        UScenario {
            name: "thread_resume",
            created: false,
            setup: |w| {
                let h = {
                    let p1 = w.us.shared.procs.get(&1).unwrap();
                    let mut q = kcore::ipc::Quota::new(
                        &mut w.jobs,
                        kcore::job::Payer::unpoliced(kcore::job::JobId::ROOT),
                    );
                    let (h, obj) = kcore::ipc::thread_object_create_in(
                        &mut kcore::ipc::Kobjs::new(&w.us.shared.reg, &mut w.us.sec),
                        p1.handles.held_mut(),
                        2,
                        &mut q,
                    )
                    .unwrap();
                    w.us.add_thread(5, 2, Some(obj)).unwrap();
                    h
                };
                ksys::thread_suspend(&mut w.us, 1, 7, h.0, 0).unwrap();
                (
                    |w, h| ksys::thread_resume(&mut w.us, 1, 7, h, 0).map(|_| ()),
                    h.0,
                )
            },
            class: Class::N,
            teardown: |w| {
                w.us.unregister_thread(5, &mut w.jobs);
            },
        },
        // SGN1: `thread_self` of a thread with no object (a process's first): the handle's room, the object and its charge
        UScenario {
            name: "thread_self",
            created: true,
            setup: |w| {
                w.us.add_thread(5, 2, None).unwrap();
                (
                    |w, _| {
                        let p = w.us.shared.procs.get(&2).unwrap();
                        let parts = w.us.parts;
                        let objs = &mut kcore::ipc::Kobjs::new(&w.us.shared.reg, &mut w.us.sec);
                        ksys::thread_self(parts, objs, &p.handles, &mut w.jobs, (2, p.job), 5)
                            .map(|_| ())
                    },
                    0,
                )
            },
            class: Class::R,
            teardown: |w| {
                w.us.unregister_thread(5, &mut w.jobs);
            },
        },
        // T257: the kill of a process that has not started is its teardown, done by the killer at once (`request_kill`, which cannot be refused):
        // with a process made by `process_create` (which made the sweep's room), holding an exception channel's kernel end and a handle (so the
        // teardown must sweep), it allocates nothing
        UScenario {
            name: "kill_unstarted",
            created: false,
            setup: |w| {
                w.us.fill_as_pool(1);
                // (a process's id is its object's koid: the one made below gets a koid, which must not meet the ids this world gave its processes by hand)
                w.us.reg.fast_forward_koid(1000);
                let kernel = kcore::pagetable::PageTable::new(&mut w.mm).unwrap();
                let h = ksys::process_create(
                    &mut w.us,
                    &mut w.mm,
                    &mut w.jobs,
                    &kernel,
                    true,
                    1,
                    0,
                    [0; 6],
                )
                .unwrap();
                let pid = w.us.procs.keys().max().unwrap();
                ksys::exception::exception_channel(
                    &mut w.us,
                    &mut w.jobs,
                    1,
                    ksys::exception::Target::Process(h),
                )
                .unwrap();
                // (a handle of its own: a channel whose other end process 1 holds)
                let p1 = w.us.shared.procs.get(&1).unwrap();
                let (a, _b) = kcore::ipc::channel_create_in(
                    &mut kcore::ipc::Kobjs::new(&w.us.shared.reg, &mut w.us.sec),
                    p1.handles.held_mut(),
                    &mut PW::quota(&mut w.jobs),
                )
                .unwrap();
                let e = p1
                    .handles
                    .held_mut()
                    .remove_for_transfer(
                        &mut kcore::ipc::Kobjs::new(&w.us.shared.reg, &mut w.us.sec),
                        a,
                    )
                    .unwrap();
                let p = w.us.shared.procs.get(&pid).unwrap();
                p.handles
                    .held_mut()
                    .insert(
                        &mut kcore::ipc::Kobjs::new(&w.us.shared.reg, &mut w.us.sec),
                        e.obj,
                        e.rights,
                    )
                    .unwrap();
                (kill_unstarted, pid)
            },
            class: Class::N,
            teardown: |_| {},
        },
        // `pager_supply` (T257) is reportable, as SYSCALLS.md says: the destination's page index may need a leaf, and a leaf that cannot be had is
        // NO_MEMORY (pages that moved stay moved; here both pages share the leaf, so nothing has); nothing else on its path allocates (the pager
        // tables' room was made at `pager_create` and at the wait)
        UScenario {
            name: "pager_supply",
            created: false,
            setup: |w| {
                pager_setup(w);
                (
                    |w, _| {
                        let [pager, vh, sh, _] = PAGER.with(|p| p.get());
                        // (the world's two processes: every space, held without an allocation, as the kernel's boot-time scratch does)
                        let mut every = ksys::Spaces::pair(&w.us.shared.procs, 1, 2);
                        let (ending, r) = ksys::pager::pager_supply(
                            &mut w.us,
                            &mut every,
                            &mut kcore::vmofam::Single::new(&mut w.mm, &mut w.vmos, &mut w.jobs),
                            &mut Tlb,
                            1,
                            [pager, vh, 3 * 4096, 2 * 4096, sh, 0],
                        );
                        drop(every);
                        if let Some(e) = ending {
                            PAGER_ENV.with(|v| {
                                ksys::pager::end_waits(v.borrow_mut().as_mut().unwrap(), &e)
                            });
                        }
                        r
                    },
                    0,
                )
            },
            class: Class::R,
            teardown: pager_teardown,
        },
        // `pager_fail` allocates nothing
        UScenario {
            name: "pager_fail",
            created: false,
            setup: |w| {
                pager_setup(w);
                (
                    |w, _| {
                        let [pager, vh, _, _] = PAGER.with(|p| p.get());
                        let mut env = PAGER_ENV.with(|v| v.borrow_mut().take()).unwrap();
                        let r = ksys::pager::pager_fail(
                            &mut w.us,
                            &mut kcore::vmofam::Single::new(&mut w.mm, &mut w.vmos, &mut w.jobs),
                            &mut env,
                            1,
                            [
                                pager,
                                vh,
                                3 * 4096,
                                2 * 4096,
                                abi::status::Status::TimedOut.code() as i64 as u64,
                                0,
                            ],
                        );
                        PAGER_ENV.with(|v| *v.borrow_mut() = Some(env));
                        r
                    },
                    0,
                )
            },
            class: Class::N,
            teardown: pager_teardown,
        },
        // AVR2: `vmo_read_async` is reportable: the record, its buffer, the object, its handle and the first step's staging each may fail, and the call says NO_MEMORY with
        // nothing charged and nothing made (the root job's usage is read back at the end); the request that the repeated call made goes with its handle at the end
        UScenario {
            name: "vmo_read_async",
            created: false,
            setup: |w| {
                pager_setup(w);
                (
                    |w, _| {
                        let [_, _, sh, _] = PAGER.with(|p| p.get());
                        let p = w.us.shared.procs.get(&1).unwrap();
                        let made = {
                            let mut mem =
                                kcore::vmofam::Single::new(&mut w.mm, &mut w.vmos, &mut w.jobs);
                            ksys::aread::create_in(
                                &mut kcore::ipc::Kobjs::new(&w.us.shared.reg, &mut w.us.sec),
                                (&p.handles, kcore::job::JobId::ROOT),
                                &mut mem,
                                (7, 3),
                                &[sh, 0, 8, 0, 0, 0],
                            )?
                        };
                        // (the first step's allocation, the staging, is the request's outcome and not the call's: the next scenario sweeps it)
                        EXEMPT.fetch_add(1, Ordering::Relaxed);
                        let mut env = PAGER_ENV.with(|v| v.borrow_mut().take()).unwrap();
                        let mut mem =
                            kcore::vmofam::Single::new(&mut w.mm, &mut w.vmos, &mut w.jobs);
                        ksys::aread::first_step(&mut env, &mut mem, made.addr, true);
                        PAGER_ENV.with(|v| *v.borrow_mut() = Some(env));
                        EXEMPT.fetch_sub(1, Ordering::Relaxed);
                        Ok(())
                    },
                    0,
                )
            },
            class: Class::R,
            teardown: pager_teardown,
        },
        // AVR2: the step allocates nothing (it copies through a chunk on the stack into the request's own buffer, an ender's step may not fail for want of memory): it completes
        // with the page's bytes with every allocation failing (class N)
        UScenario {
            name: "vmo_read_async_step",
            created: false,
            setup: |w| {
                pager_setup(w);
                let [_, _, sh, _] = PAGER.with(|p| p.get());
                let p = w.us.shared.procs.get(&1).unwrap();
                let made = {
                    let mut mem = kcore::vmofam::Single::new(&mut w.mm, &mut w.vmos, &mut w.jobs);
                    ksys::aread::create_in(
                        &mut kcore::ipc::Kobjs::new(&w.us.shared.reg, &mut w.us.sec),
                        (&p.handles, kcore::job::JobId::ROOT),
                        &mut mem,
                        (7, 3),
                        &[sh, 0, 8, 0, 0, 0],
                    )
                    .unwrap()
                };
                (
                    |w, addr| {
                        let mut env = PAGER_ENV.with(|v| v.borrow_mut().take()).unwrap();
                        let mut mem =
                            kcore::vmofam::Single::new(&mut w.mm, &mut w.vmos, &mut w.jobs);
                        ksys::aread::first_step(&mut env, &mut mem, addr as usize, true);
                        PAGER_ENV.with(|v| *v.borrow_mut() = Some(env));
                        match klock::waitlist::req_at(addr as usize).outcome() {
                            Some(Ok(())) => Ok(()),
                            other => panic!("the stepped request is not complete OK: {other:?}"),
                        }
                    },
                    made.addr as u64,
                )
            },
            class: Class::N,
            teardown: pager_teardown,
        },
        // AVR2: `vmo_read_result`'s one allocation (the room for the bytes, made with no lock held) is reportable: NO_MEMORY, and the same call again succeeds
        UScenario {
            name: "vmo_read_result",
            created: false,
            setup: |w| {
                pager_setup(w);
                let [_, _, sh, _] = PAGER.with(|p| p.get());
                let p = w.us.shared.procs.get(&1).unwrap();
                let made = {
                    let mut mem = kcore::vmofam::Single::new(&mut w.mm, &mut w.vmos, &mut w.jobs);
                    ksys::aread::create_in(
                        &mut kcore::ipc::Kobjs::new(&w.us.shared.reg, &mut w.us.sec),
                        (&p.handles, kcore::job::JobId::ROOT),
                        &mut mem,
                        (7, 3),
                        &[sh, 0, 8, 0, 0, 0],
                    )
                    .unwrap()
                };
                let mut env = PAGER_ENV.with(|v| v.borrow_mut().take()).unwrap();
                let mut mem = kcore::vmofam::Single::new(&mut w.mm, &mut w.vmos, &mut w.jobs);
                ksys::aread::first_step(&mut env, &mut mem, made.addr, true);
                PAGER_ENV.with(|v| *v.borrow_mut() = Some(env));
                (
                    |w, h| {
                        let p = w.us.shared.procs.get(&1).unwrap();
                        let out = ksys::aread::result_in(
                            &w.us.shared.reg,
                            &p.handles,
                            abi::Handle(h),
                            8,
                        )?;
                        assert_eq!((out.outcome, out.actual), (0, 8));
                        assert!(out.bytes.iter().all(|&b| b == 0x42));
                        Ok(())
                    },
                    made.handle.0,
                )
            },
            class: Class::R,
            teardown: pager_teardown,
        },
        // OSP5 item 4 (KT9): the last handle to a pager went; its object's body brings the kernel's end of its request channel, so the cleanup
        // (`pager_destroyed`: every wait fails, the end is closed) looks nothing up and allocates nothing
        UScenario {
            name: "pager_destroyed",
            created: false,
            setup: |w| {
                pager_setup(w);
                let body = pager_close(w);
                PAGER_BODY.with(|b| *b.borrow_mut() = Some(body));
                (
                    |w, _| {
                        let mut body = PAGER_BODY.with(|b| b.borrow_mut().take()).unwrap();
                        let end = body.end;
                        let mut env = PAGER_ENV.with(|v| v.borrow_mut().take()).unwrap();
                        ksys::pager::pager_destroyed(
                            &mut env,
                            &mut kcore::vmofam::Single::new(&mut w.mm, &mut w.vmos, &mut w.jobs),
                            &mut body,
                        );
                        PAGER_ENV.with(|v| *v.borrow_mut() = Some(env));
                        if w.us.shared.ktable.get(end).is_ok() {
                            return Err(abi::status::Status::BadState);
                        }
                        Ok(())
                    },
                    0,
                )
            },
            class: Class::N,
            teardown: pager_waits_end,
        },
        // OSP5 item 4 (KT9): a job's exception channel whose user end closed is reaped from the job's own record (its end taken out under the job's
        // lock, closed after), allocating nothing
        UScenario {
            name: "job_channel_reaped",
            created: false,
            setup: |w| {
                let ch = exception_channel_on(w, true);
                let p = w.us.shared.procs.get(&1).unwrap();
                p.handles
                    .held_mut()
                    .close(
                        &mut kcore::ipc::Kobjs::new(&w.us.shared.reg, &mut w.us.sec),
                        abi::Handle(ch),
                    )
                    .unwrap();
                (
                    |w, _| {
                        ksys::exception::reap_closed_job_channels(&mut w.us, &mut w.jobs);
                        if w.jobs.heads().any_channel() {
                            return Err(abi::status::Status::BadState);
                        }
                        Ok(())
                    },
                    0,
                )
            },
            class: Class::N,
            teardown: |_| {},
        },
        // JBO2 (KT9): a job object with an exception channel is destroyed (its last handle closed, no process counted in it): the owner's cleanup takes
        // the end out of the dead body with the head's bit and closes it, allocating nothing
        UScenario {
            name: "job_object_destroyed_with_channel",
            created: false,
            setup: |w| {
                let p = w.us.shared.procs.get(&1).unwrap();
                let h = kcore::ipc::job_object_create(
                    &mut kcore::ipc::Kobjs::new(&w.us.shared.reg, &mut w.us.sec),
                    p.handles.held_mut(),
                    kcore::job::JobId::ROOT,
                    abi::rights::Rights::JOB,
                    &mut kcore::ipc::Quota::new(
                        &mut w.jobs,
                        kcore::job::Payer::unpoliced(kcore::job::JobId::ROOT),
                    ),
                )
                .unwrap();
                let ch = ksys::exception::exception_channel(
                    &mut w.us,
                    &mut w.jobs,
                    1,
                    ksys::exception::Target::Job(h.0),
                )
                .unwrap();
                let p = w.us.shared.procs.get(&1).unwrap();
                p.handles
                    .held_mut()
                    .close(
                        &mut kcore::ipc::Kobjs::new(&w.us.shared.reg, &mut w.us.sec),
                        h,
                    )
                    .unwrap();
                (
                    |w, _| {
                        while let Some(o) = w.us.objs().take_cleanup() {
                            if let kcore::ipc::KObj::Job(j) = o {
                                ksys::job_object_destroyed(&mut w.us, &mut w.jobs, &j);
                            }
                        }
                        if w.jobs.heads().any_channel()
                            || w.jobs.heads().obj(kcore::job::JobId::ROOT).is_some()
                        {
                            return Err(abi::status::Status::BadState);
                        }
                        Ok(())
                    },
                    ch,
                )
            },
            class: Class::N,
            // (the handler's end, which reads PEER_CLOSED now, goes with process 1's handles)
            teardown: |_| {},
        },
    ]
}

/// `request_kill` of process `pid`, which has not started, as the kernel does it (`wake.rs` `request_kill_held`, then `lifecycle.rs` `teardown`):
/// out of the table, its handles drained and the kernel's ends closed, a pass asked for (and run by the collector), the dead objects' cleanup, its address space
/// and VMOs, its credits, and its object TERMINATED. An allocation anywhere here would be one a kill cannot refuse.
fn kill_unstarted(w: &mut UW, pid: u64) -> Result<(), abi::status::Status> {
    use kcore::job::Resource;
    let p =
        w.us.shared
            .procs
            .get(&pid)
            .ok_or(abi::status::Status::BadState)?;
    if p.state() != ksys::ProcState::Created {
        return Err(abi::status::Status::BadState);
    }
    p.aspace.set_exit_code(-9);
    let mut process =
        w.us.procs
            .remove(&pid)
            .unwrap()
            .reclaim(&mut klock::ptab::KernelQuiesce(|_| ()), 1)
            .ok()
            .expect("no reader");
    let (charge, regions) = {
        let a = process.aspace.held_ref();
        (a.table_pages().saturating_add(1), a.regions_paid())
    };
    // the handles and the kernel's ends
    while !process.handles.held_mut().drain_some(&mut w.us.objs(), 256) {}
    for end in {
        let mut g = process.lock();
        [g.kernel_end.take(), g.exc_channel.take()]
    }
    .into_iter()
    .flatten()
    {
        let _ = w.us.shared.ktable.lock().close(
            &mut kcore::ipc::Kobjs::new(&w.us.shared.reg, &mut w.us.sec),
            end,
        );
    }
    ksys::exception::reap_closed_job_channels(&mut w.us, &mut w.jobs);
    // KSC6: the teardown asks for a pass in the section that read its mark, allocates nothing for it and is over; the collector's pass runs after it, here under
    // the same failing allocator (a pass that finds no memory ends without freeing what is reachable, T177)
    let mark = w.us.reg.sweep_epoch();
    let _kick = w.us.reg.request_pass_after(mark);
    let mut steps = 0;
    let mut pass = kcore::collect::Collector::new();
    while w.us.collect_unit(&mut pass, 256) != ksys::Unit::Idle {
        steps += 1;
        assert!(steps < 10_000, "the pass does not end");
    }
    while !w.us.objs().release_step(kcore::object::RELEASE_UNITS) {}
    w.cleanup();
    // the memory: the mappings, the tables, the VMOs
    let mut aspace = klock::aslock::AsCell::vacate(&mut process.aspace);
    let mut gone = kcore::aspace::Gone::new();
    loop {
        let mut mem = kcore::vmofam::Single::new(&mut w.mm, &mut w.vmos, &mut w.jobs);
        let done = aspace.destroy_user_chunk_in(&mut mem, 64, &mut gone);
        gone.release(&mut mem);
        if done {
            break;
        }
    }
    while !aspace.destroy_tables_chunk(&mut w.mm, 64) {}
    aspace.finish_destroy_user(&mut w.mm);
    while let Some(id) = process.lock().vmos.pop() {
        let _ = w.vmos.release(&mut w.mm, &mut w.jobs, id.id);
    }
    // the credits, and the end
    let job = process.job;
    w.jobs.credit_frames(job, charge);
    w.jobs.credit(
        job,
        Resource::KernelBytes,
        regions * kcore::job::REGION_RECORD_BYTES,
    );
    w.jobs.credit(
        job,
        Resource::KernelBytes,
        process.handles.held_mut().charged(),
    );
    w.jobs
        .credit(job, Resource::KernelBytes, kcore::job::PROCESS_RECORD_BYTES);
    let cell = std::sync::Arc::clone(&process.aspace);
    let obj = process.obj();
    drop(process);
    w.us.as_pool.give(cell);
    w.jobs.credit(job, Resource::Processes, 1);
    kcore::ipc::sync_job_signals(&mut w.us.objs(), &mut w.jobs, job);
    w.jobs.release(job);
    if let Some(obj) = obj {
        kcore::ipc::process_mark_terminated(&mut w.us.objs(), obj, -9);
    }
    Ok(())
}

thread_local! {
    /// The pager scenarios' handles in process 1: the pager, its VMO, the source VMO; and the pager's id.
    static PAGER: std::cell::Cell<[u64; 4]> = const { std::cell::Cell::new([0; 4]) };
    /// The pager scenarios' env (OMM1: made in the setup, so that the scenario allocates nothing for it) and its waiters' nodes (kept until each ended).
    static PAGER_ENV: std::cell::RefCell<Option<ksys::pager::HostEnv>> = const { std::cell::RefCell::new(None) };
    static PAGER_NODES: std::cell::RefCell<Vec<(kcore::object::ObjId, Box<kcore::pager::WaitNode>)>> = const { std::cell::RefCell::new(Vec::new()) };
}

/// A pager of process 1's, a VMO of 8 pages it serves with threads 10 and 11 waiting for pages 3 and 4, and a source VMO of two committed pages.
fn pager_setup(w: &mut UW) {
    use abi::rights::Rights;
    use kcore::job::JobId;
    let (pager, _chan) = ksys::pager::pager_create(&mut w.us, &mut w.jobs, 1, [0; 6]).unwrap();
    let (id, pobj) = {
        let p = w.us.shared.procs.get(&1).unwrap();
        kcore::ipc::pager_ref_of(
            &w.us.shared.reg,
            &p.handles,
            abi::Handle(pager),
            Rights::NONE,
        )
        .unwrap()
    };
    let vmo = w
        .vmos
        .create_pager_file_in(
            &mut w.jobs,
            JobId::ROOT,
            (id, Some(pobj)),
            0x77,
            (8 * 4096, 1),
            w.vmos.host_uids(1),
            0,
        )
        .unwrap();
    let src = w.vmos.create(&mut w.jobs, 2).id;
    w.vmos
        .write(&mut w.mm, &mut w.jobs, src, 0, &[0x42; 2 * 4096])
        .unwrap();
    let handle = |w: &mut UW, v, rights| {
        let p = w.us.shared.procs.get(&1).unwrap();
        kcore::ipc::vmo_object_create_with(
            &mut kcore::ipc::Kobjs::new(&w.us.shared.reg, &mut w.us.sec),
            p.handles.held_mut(),
            v,
            rights,
            &mut kcore::ipc::Quota::new(&mut w.jobs, kcore::job::Payer::unpoliced(JobId::ROOT)),
        )
        .unwrap()
        .0
    };
    let vh = handle(w, vmo, Rights::PAGER_FILE);
    let sh = handle(w, w.vmos.vr(src), Rights::VMO);
    let mut env = ksys::pager::HostEnv::new(&w.us, &w.jobs);
    for (tid, page) in [(10, 3), (11, 4)] {
        let node = Box::new(kcore::pager::WaitNode::new(tid, vmo, page));
        let mut mem = kcore::vmofam::Single::new(&mut w.mm, &mut w.vmos, &mut w.jobs);
        let need = kcore::aspace::PagerNeed {
            pager: u32::try_from(id).unwrap(),
            vmo,
            page,
            pages: 1,
        };
        assert_eq!(
            ksys::pager::pager_wait_begin(&env, &mut mem, &node, need, pobj),
            ksys::pager::Begin::Linked
        );
        ksys::pager::pager_flush(&mut env, &mut mem, pobj);
        PAGER_NODES.with(|n| n.borrow_mut().push((pobj, node)));
    }
    PAGER_ENV.with(|v| *v.borrow_mut() = Some(env));
    PAGER.with(|p| p.set([pager, vh, sh, id]));
}

/// The pager goes (as the kernel does when its last handle closes), and the waits it ended are collected.
fn pager_teardown(w: &mut UW) {
    let mut body = pager_close(w);
    let mut env = PAGER_ENV.with(|v| v.borrow_mut().take()).unwrap();
    ksys::pager::pager_destroyed(
        &mut env,
        &mut kcore::vmofam::Single::new(&mut w.mm, &mut w.vmos, &mut w.jobs),
        &mut body,
    );
    PAGER_ENV.with(|v| *v.borrow_mut() = Some(env));
    pager_waits_end(w);
}

/// The waits of the pager scenarios' threads end (each node's own leave), and the env goes.
fn pager_waits_end(_w: &mut UW) {
    let env = PAGER_ENV.with(|v| v.borrow_mut().take());
    for (obj, node) in PAGER_NODES.with(|n| std::mem::take(&mut *n.borrow_mut())) {
        if let Some(env) = env.as_ref() {
            let _ = ksys::pager::pager_wait_leave(env, obj, &node);
        }
    }
}

/// Close process 1's handle to the scenario's pager, its last: the object goes, and its body (its id and its request channel's kernel end, OSP5 item 4) is
/// what the kernel's cleanup hands `pager_destroyed`. The other objects the close left dead are cleaned as `UW::cleanup` does.
fn pager_close(w: &mut UW) -> kcore::ipc::PagerObj {
    let pager = PAGER.with(|p| p.get())[0];
    let p = w.us.shared.procs.get(&1).unwrap();
    p.handles
        .held_mut()
        .close(
            &mut kcore::ipc::Kobjs::new(&w.us.shared.reg, &mut w.us.sec),
            abi::Handle(pager),
        )
        .unwrap();
    let mut body = None;
    while let Some(o) = w.us.objs().take_cleanup() {
        match o {
            kcore::ipc::KObj::Pager(b) => body = Some(b),
            kcore::ipc::KObj::Vmo(id, _) => {
                let _ = w.vmos.release(&mut w.mm, &mut w.jobs, id.id);
            }
            kcore::ipc::KObj::Job(j) => ksys::job_object_destroyed(&mut w.us, &mut w.jobs, &j),
            _ => {}
        }
    }
    body.expect("the pager's object went")
}

thread_local! {
    /// The body of the pager `pager_destroyed`'s scenario destroyed in its setup.
    static PAGER_BODY: std::cell::RefCell<Option<kcore::ipc::PagerObj>> = const { std::cell::RefCell::new(None) };
}

thread_local! {
    /// The exception `exception_gone`'s scenario hands from its setup to its call.
    static GONE: std::cell::RefCell<Option<kcore::ipc::ExceptionObj>> = const { std::cell::RefCell::new(None) };
}

/// An exception channel set by process 1 on process 2 (`job`: on its job, the root), unarmed: the user end's handle.
fn exception_channel_on(w: &mut UW, job: bool) -> u64 {
    let target = if job {
        let p = w.us.shared.procs.get(&1).unwrap();
        let h = kcore::ipc::job_object_create(
            &mut kcore::ipc::Kobjs::new(&w.us.shared.reg, &mut w.us.sec),
            p.handles.held_mut(),
            kcore::job::JobId::ROOT,
            abi::rights::Rights::JOB,
            &mut kcore::ipc::Quota::new(
                &mut w.jobs,
                kcore::job::Payer::unpoliced(kcore::job::JobId::ROOT),
            ),
        )
        .unwrap();
        ksys::exception::Target::Job(h.0)
    } else {
        ksys::exception::Target::Process(w.ph)
    };
    ksys::exception::exception_channel(&mut w.us, &mut w.jobs, 1, target).unwrap()
}

/// Thread 5 of process 2 faults once: delivered, and it stops. NO_MEMORY when no level took it.
fn deliver_once(w: &mut UW, _: u64) -> Result<(), abi::status::Status> {
    let f = ksys::exception::Fault {
        kind: 2,
        pc: CODE,
        address: 0,
        cause: 2,
    };
    if !ksys::exception::deliver(&mut w.us, &mut w.jobs, 2, 5, &f, None) {
        return Err(abi::status::Status::NoMemory);
    }
    ksys::exception::stop_thread(&w.us, 5);
    Ok(())
}

/// Thread 5 of process 2 faulted and the fault is in process 1's channel, read: the exception's handle in process 1.
fn delivered(w: &mut UW) -> u64 {
    w.us.add_thread(5, 2, None).unwrap();
    let ch = exception_channel_on(w, false);
    deliver_once(w, 0).unwrap();
    let p = w.us.shared.procs.get(&1).unwrap();
    let r = kcore::ipc::channel_read_in(
        &mut kcore::ipc::Kobjs::new(&w.us.shared.reg, &mut w.us.sec),
        p.handles.held_mut(),
        abi::Handle(ch),
        64,
        4,
        &mut w.jobs,
    )
    .unwrap();
    r.handles[1].0
}

/// `delivered`, with the root job's channel made first and then process 2's (so thread 5's room is made one level deep and deepened to two).
fn delivered_with_the_job(w: &mut UW) -> u64 {
    w.us.add_thread(5, 2, None).unwrap();
    let _ = exception_channel_on(w, true);
    let ch = exception_channel_on(w, false);
    deliver_once(w, 0).unwrap();
    let p = w.us.shared.procs.get(&1).unwrap();
    let r = kcore::ipc::channel_read_in(
        &mut kcore::ipc::Kobjs::new(&w.us.shared.reg, &mut w.us.sec),
        p.handles.held_mut(),
        abi::Handle(ch),
        64,
        4,
        &mut w.jobs,
    )
    .unwrap();
    r.handles[1].0
}

fn uchild(name: &str, n: usize, persist: bool) {
    let sc = uscenarios()
        .into_iter()
        .find(|s| s.name == name)
        .expect("scenario");
    let mut w = uworld(sc.created);
    let (call, aux) = (sc.setup)(&mut w);
    failalloc::set_persist(persist);
    start(n);
    arm();
    let r = call(&mut w, aux);
    w.cleanup();
    let made = disarm();
    if sc.class == Class::N {
        assert_eq!(
            made, 0,
            "scenario {name}: a class-N call made {made} allocations"
        );
    }
    if sc.class != Class::R {
        assert!(
            r.is_ok(),
            "scenario {name}, failing allocation {n}: the call failed with {r:?}"
        );
    } else if n <= made {
        // the failing allocation was reached: the call must say NO_MEMORY, and the same call made again, with memory, must succeed
        assert_eq!(
            r,
            Err(abi::status::Status::NoMemory),
            "scenario {name}, failing allocation {n}: the call returned {r:?}, not NO_MEMORY"
        );
        failalloc::set_persist(false);
        let again = call(&mut w, aux);
        w.cleanup();
        assert!(
            again.is_ok(),
            "scenario {name}, failing allocation {n}: after NO_MEMORY the same call, with memory, returned {again:?}: work was lost"
        );
    } else {
        assert!(r.is_ok(), "scenario {name}: the call failed with {r:?}");
    }
    failalloc::set_persist(false);
    (sc.teardown)(&mut w);
    for p in w.us.shared.procs.values() {
        p.handles
            .held_mut()
            .drain(&mut kcore::ipc::Kobjs::new(&w.us.shared.reg, &mut w.us.sec));
    }
    w.cleanup();
    w.us.objs().sweep(&[]);
    w.cleanup();
    assert_eq!(
        w.us.reg.live(),
        0,
        "scenario {name}, failing allocation {n}: objects alive after every handle was closed"
    );
    println!("ALLOCS={made}");
}

// ---- the device-domain calls (IOMMU6): a world with the simulated IOMMU, as `iodomain_calls.rs` has ----

use common::iohost::{Host, IoMem};

type IGo<'a, 'm> = &'a mut dyn FnMut(&mut Host<'m>, usize, [u64; 6]) -> Reply;

struct IScenario {
    name: &'static str,
    run: for<'a, 'm> fn(&mut Host<'m>, IGo<'a, 'm>),
}

/// A domain for device 5 and a DMA VMO of `pages` pages, made unarmed: (resource, domain, VMO).
fn idomain(h: &mut Host, pages: u64) -> (u64, u64, u64) {
    let res = h.resource();
    let d = h.domain(res, 5);
    let v = h.dma(res, pages);
    (res, d, v)
}

fn iscenarios() -> Vec<IScenario> {
    vec![
        IScenario {
            name: "iodomain_create",
            run: |h, go| {
                let res = h.resource();
                let _ = go(h, nr::IODOMAIN_CREATE, [res, 3, 0, 0, 0, 0]);
            },
        },
        IScenario {
            name: "vmo_create_dma_in",
            run: |h, go| {
                let res = h.resource();
                let _ = go(h, nr::VMO_CREATE_DMA_IN, [res, 70, 0, 0, 0, 0]);
            },
        },
        IScenario {
            name: "iodomain_map_and_unmap",
            run: |h, go| {
                let (_, d, v) = idomain(h, 4);
                if let Ok((Some(io), _)) = go(h, nr::IODOMAIN_MAP, [d, v, 0, 4, 3, 0]) {
                    let _ = go(h, nr::IODOMAIN_UNMAP, [d, io, 4, 0, 0, 0]);
                }
            },
        },
        IScenario {
            name: "iodomain_map_past_a_step",
            run: |h, go| {
                let (_, d, v) = idomain(h, 130);
                if let Ok((Some(io), _)) = go(h, nr::IODOMAIN_MAP, [d, v, 0, 130, 1, 0]) {
                    let _ = go(h, nr::IODOMAIN_UNMAP, [d, io, 130, 0, 0, 0]);
                }
            },
        },
        // (IOL6) a map whose range goes above the allocator's first chunk: the chunk is charged and made between two holds, and refused whole
        IScenario {
            name: "iodomain_map_above_the_made_chunks",
            run: |h, go| {
                const PAGES: u64 = 30_721; // from page 2048 of the window: one page into the second chunk
                h.w.vmos.set_dma_total_cap(40_000);
                let (_, d, v) = idomain(h, PAGES);
                if let Ok((Some(io), _)) = go(h, nr::IODOMAIN_MAP, [d, v, 0, PAGES, 1, 0]) {
                    let _ = go(h, nr::IODOMAIN_UNMAP, [d, io, PAGES, 0, 0, 0]);
                }
            },
        },
        IScenario {
            name: "iodomain_destroy_with_mappings",
            run: |h, go| {
                let (_, d, v) = idomain(h, 8);
                h.map(d, v, 0, 8, 3);
                h.map(d, v, 2, 3, 1);
                let _ = go(h, nr::IODOMAIN_DESTROY, [d, 0, 0, 0, 0, 0]);
            },
        },
        IScenario {
            name: "iodomain_close_with_mappings",
            run: |h, go| {
                let (_, d, v) = idomain(h, 8);
                h.map(d, v, 0, 8, 3);
                let _ = go(h, nr::HANDLE_CLOSE, [d, 0, 0, 0, 0, 0]);
            },
        },
        IScenario {
            name: "iodomain_fault_read",
            run: |h, go| {
                let (_, d, _) = idomain(h, 1);
                let _ = h.sim.write(5, 0x7000, 1);
                h.fault_interrupt();
                let _ = go(h, nr::IODOMAIN_FAULT_READ, [d, 0, 0, 0, 0, 0]);
            },
        },
        // (IOMMU7) a vector granted, signalled, acknowledged, moved and revoked; and a destruction that revokes them
        IScenario {
            name: "iodomain_grant_vector",
            run: |h, go| {
                let (_, d, _) = idomain(h, 1);
                let _ = go(h, nr::IODOMAIN_GRANT_VECTOR, [d, 3, 0, 0, 0, 0]);
            },
        },
        IScenario {
            name: "vector_ack_and_move",
            run: |h, go| {
                let (_, d, _) = idomain(h, 1);
                let (x, _) = h.grant(d, 0);
                let _ = h.signal(5, 0);
                let _ = go(h, nr::INTERRUPT_ACK, [x, 0, 0, 0, 0, 0]);
                h.harts.here = 2;
                let _ = go(h, nr::INTERRUPT_DELIVER_HERE, [x, 0, 0, 0, 0, 0]);
                let _ = go(h, nr::HANDLE_CLOSE, [x, 0, 0, 0, 0, 0]);
            },
        },
        IScenario {
            name: "iodomain_destroy_with_vectors",
            run: |h, go| {
                let (_, d, _) = idomain(h, 1);
                h.grant(d, 0);
                h.grant(d, 9);
                let _ = go(h, nr::IODOMAIN_DESTROY, [d, 0, 0, 0, 0, 0]);
            },
        },
        IScenario {
            name: "job_set_limits_with_io_fields",
            run: |h, go| {
                let job = h.child_job([UNLIMITED_6; 6]);
                let rec: Vec<u8> = [
                    UNLIMITED_6,
                    UNLIMITED_6,
                    UNLIMITED_6,
                    UNLIMITED_6,
                    UNLIMITED_6,
                    UNLIMITED_6,
                    0,
                    UNLIMITED_6,
                    6,
                    0,
                    10,
                    2,
                ]
                .iter()
                .flat_map(|v| v.to_le_bytes())
                .collect();
                h.w.poke(BASE, &rec);
                let _ = go(h, nr::JOB_SET_LIMITS, [job, BASE, 96, 0, 0, 0]);
            },
        },
    ]
}

const UNLIMITED_6: u64 = kcore::job::UNLIMITED;

fn ichild(name: &str, n: usize, persist: bool) {
    let sc = iscenarios()
        .into_iter()
        .find(|s| s.name == name)
        .expect("scenario");
    let mem = IoMem::default();
    let mut h = if name == "iodomain_map_above_the_made_chunks" {
        // (a DMA VMO of a chunk's worth of pages: more frames than the usual host has)
        Host::with_world(&mem, common::world_with_frames(64, 40_000))
    } else {
        Host::new(&mem)
    };
    h.w.poke(BASE, &[0; 64]); // (the scenarios' scratch page, committed before the free frames are counted)
    let free = h.w.mm.db.free_count();
    let free_ids = h.ids.free_total();
    let kernel_bytes = h.kernel_bytes(kcore::job::JobId::ROOT);
    failalloc::set_persist(persist);
    let mut made = 0;
    start(n);
    let mut go = |h: &mut Host, nr: usize, a: [u64; 6]| -> Reply {
        arm();
        let r = match ksys::wide_argument_error(nr, &a) {
            Some(st) => Err((st, None, None)),
            None => h.call(nr, a),
        };
        let this = disarm() - made;
        if made < n && n <= made + this {
            if let Err((st, _, _)) = &r {
                assert!(
                    matches!(*st, abi::status::Status::NoMemory),
                    "scenario {name}, failing allocation {n}: the call returned {st:?}, not NO_MEMORY"
                );
                made += this;
                let was = failalloc::set_persist(false);
                let again = h.call(nr, a);
                failalloc::set_persist(was);
                assert!(
                    again.is_ok(),
                    "scenario {name}, failing allocation {n}: after NO_MEMORY the same call, with memory, returned {again:?}: work was lost (call {nr} {a:?})"
                );
                return r;
            }
        }
        made += this;
        r
    };
    (sc.run)(&mut h, &mut go);
    failalloc::set_persist(false);
    // everything closed: no domain, no mapping, no hold, nothing charged, every frame back
    h.w.handles.drain(&mut h.w.objs.cx());
    h.settle();
    h.w.objs.cx().sweep(&[]);
    h.settle();
    let st = h.store.stats();
    assert_eq!(
        (
            st.domains,
            st.holds_leaked,
            st.pages_leaked,
            st.tables_leaked
        ),
        (0, 0, 0, 0),
        "scenario {name}, failing allocation {n}: domains or leaks left"
    );
    assert!(
        h.timeouts.is_empty(),
        "scenario {name}, failing allocation {n}: a fence timed out"
    );
    // (IOMMU7) no vector route, identity or charge left behind
    let c = h.vecs.counts();
    assert_eq!(
        (c.live, c.dead, c.leaked, h.ids.free_total(), h.no_route),
        (0, 0, 0, free_ids, 0),
        "scenario {name}, failing allocation {n}: a vector or an identity left: {c:?}"
    );
    assert_eq!(
        h.w.jobs
            .io_usage(kcore::job::JobId::ROOT, kcore::job::IoResource::Vectors),
        Some(0),
        "scenario {name}, failing allocation {n}: vectors still charged"
    );
    assert_eq!(
        h.w.objs.live(),
        0,
        "scenario {name}, failing allocation {n}: objects alive after every handle was closed"
    );
    assert_eq!(
        h.io_used(kcore::job::JobId::ROOT),
        0,
        "scenario {name}, failing allocation {n}: I/O-mapped pages still charged"
    );
    for r in [
        kcore::job::Resource::Objects,
        kcore::job::Resource::IpcBytes,
    ] {
        let used =
            h.w.jobs
                .usage(kcore::job::JobId::ROOT)
                .map_or(0, |u| u.get(r));
        assert_eq!(
            used, 0,
            "scenario {name}, failing allocation {n}: the root job still holds {used} of {r:?}"
        );
    }
    // (IOL6: the chunks of a domain's I/O address allocator, charged to the job by the maps that made them, are credited with the domain)
    assert_eq!(
        h.kernel_bytes(kcore::job::JobId::ROOT),
        kernel_bytes,
        "scenario {name}, failing allocation {n}: kernel bytes still charged"
    );
    assert_eq!(
        h.w.mm.db.free_count(),
        free,
        "scenario {name}, failing allocation {n}: frames not given back"
    );
    audit(&mut h.w).unwrap_or_else(|e| panic!("scenario {name}, failing allocation {n}: {e}"));
    failalloc::report_count();
}

/// OD440 (IPK2): a write of up to `PIPE_BUF` bytes to an empty socket is taken with the heap out altogether (the bytes copied from user memory straight into the end's
/// reserve page), through the full path, and what it queued reads back whole once the heap is back.
#[test]
fn a_write_to_an_empty_socket_is_taken_with_the_heap_out() {
    for len in [1usize, 6, 300, 4096] {
        let mut w = world();
        let (x, y) = w.pair(nr::SOCKET_CREATE);
        let bytes: Vec<u8> = (0..len).map(|i| (i % 251) as u8).collect();
        w.poke(BASE, &bytes);
        failalloc::set_persist(true);
        start(1);
        arm();
        let r = dispatch(&mut w, nr::SOCKET_WRITE, [x, BASE, len as u64, 0, 0, 0]);
        disarm();
        failalloc::set_persist(false);
        assert_eq!(
            r.map(|(n, _)| n),
            Ok(Some(len as u64)),
            "a write of {len} bytes with the heap out"
        );
        let got = w.ok(nr::SOCKET_READ, [y, BASE + 0x400, 8192, 0, 0, 0]);
        assert_eq!(got.0, Some(len as u64), "the read");
        assert_eq!(w.peek(BASE + 0x400, len), bytes, "the bytes");
    }
}

/// The same with a bad pointer: the reserve the copy claimed goes back, so the next write (a good one, the heap still out) is taken.
#[test]
fn a_failed_copy_with_the_heap_out_gives_the_reserve_back() {
    let mut w = world();
    let (x, _y) = w.pair(nr::SOCKET_CREATE);
    w.poke(BASE, b"hello");
    failalloc::set_persist(true);
    start(1);
    arm();
    let bad = dispatch(&mut w, nr::SOCKET_WRITE, [x, 0x10, 5, 0, 0, 0]);
    let good = dispatch(&mut w, nr::SOCKET_WRITE, [x, BASE, 5, 0, 0, 0]);
    disarm();
    failalloc::set_persist(false);
    assert!(bad.is_err(), "a bad pointer: {bad:?}");
    assert_eq!(good.map(|(n, _)| n), Ok(Some(5)), "the reserve came back");
}

/// WN4: a `port_wait_many` with packets queued allocates nothing: with the N-th allocation and every one after it failing, for every N, it delivers
/// them all.
#[test]
fn a_port_poll_with_packets_queued_takes_no_memory() {
    for n in 1..=8usize {
        let mut w = world();
        let port = w.ok(nr::PORT_CREATE, [0; 6]).0.unwrap();
        for key in 0..20u64 {
            w.ok(nr::PORT_QUEUE, [port, key, 0, 0, 0, 0]);
        }
        // (the buffer's pages are there: supplying one is not the poll's allocation)
        w.poke(BASE, &[0; 64 * 48]);
        failalloc::set_persist(true);
        start(n);
        arm();
        let r = {
            let World {
                objs,
                handles,
                aspace,
                mm,
                vmos,
                jobs,
                ..
            } = &mut w;
            ksys::port_poll_many(
                &mut objs.cx(),
                handles,
                aspace,
                &mut kcore::vmofam::Single::new(mm, vmos, jobs),
                abi::Handle(port),
                BASE,
                64,
                48,
            )
        };
        let made = disarm();
        failalloc::set_persist(false);
        assert_eq!(r, Ok(20), "failing allocation {n}");
        assert_eq!(made, 0, "allocations of the poll, failing allocation {n}");
    }
}

/// WN4: a copy of a page or less, across a page boundary, allocates nothing (the hot `port_wait_many`'s copy of a round's records).
#[test]
fn a_copy_of_a_page_or_less_takes_no_memory() {
    let mut w = world();
    let data = vec![7u8; 4096];
    w.poke(BASE, &[0; 3 * 4096]);
    failalloc::set_persist(true);
    start(1);
    arm();
    let r = kcore::usercopy::copy_to_user_in(
        &mut w.aspace,
        &mut kcore::vmofam::Single::new(&mut w.mm, &mut w.vmos, &mut w.jobs),
        BASE + 100,
        &data,
    );
    let made = disarm();
    failalloc::set_persist(false);
    assert_eq!((r, made), (Ok(()), 0));
    assert_eq!(w.peek(BASE + 100, 4096), data);
}

// ---- the calls that make nothing (WN5): a call `ksys::entry` calls `Nothing` never answers NO_MEMORY, whichever allocation fails. Each scenario
// makes its one call over a **thread's own section** (`Section::new_own`), which is where the kernel runs it when the heap has no call context to
// give: that section allocates nothing under a lock, so a path that needs to is a finding here too. ----

/// A `Nothing` call over the world: what it needs, made unarmed, and the call. `defer`: a big read is made as the kernel makes it.
struct NScenario {
    name: &'static str,
    defer: bool,
    setup: fn(&mut World) -> (usize, [u64; 6]),
}

/// A socket pair with `len` bytes queued for the second end (its read buffers' pages touched, so no page is made by the armed call).
fn n_queued(w: &mut World, flags: u64, len: usize) -> (u64, u64) {
    let (x, y) = w.ok(nr::SOCKET_CREATE, [0, flags, 0, 0, 0, 0]);
    let (x, y) = (x.unwrap(), y.unwrap());
    w.poke(BASE, &vec![7u8; len]);
    w.poke(BASE + 0x3800, &vec![0u8; len]);
    w.ok(nr::SOCKET_WRITE, [x, BASE, len as u64, 0, 0, 0]);
    (x, y)
}

/// The record and vector of a `socket_readv` of `bufs` (offsets from `BASE + 0x3800` and lengths), and the call's arguments.
fn n_readv(w: &mut World, y: u64, flags: u64, bufs: &[(u64, u64)]) -> (usize, [u64; 6]) {
    let (rec, iov) = (BASE + 0x2000, BASE + 0x2100);
    let v: Vec<u8> = bufs
        .iter()
        .flat_map(|&(at, len)| [BASE + 0x3800 + at, len])
        .flat_map(|x| x.to_le_bytes())
        .collect();
    w.poke(iov, &v);
    let words: Vec<u8> = [1u64, iov, bufs.len() as u64, flags]
        .iter()
        .flat_map(|x| x.to_le_bytes())
        .collect();
    w.poke(rec, &words);
    (nr::SOCKET_READV, [y, rec, 32, 0, 0, 0])
}

/// A socket made with RIGHTS whose second end has `abc` queued with a handle carried (a rights record).
fn n_rights_queued(w: &mut World) -> u64 {
    let (x, y) = w.ok(
        nr::SOCKET_CREATE,
        [0, abi::socket_create_flags::RIGHTS, 0, 0, 0, 0],
    );
    let (x, y) = (x.unwrap(), y.unwrap());
    let e = w.ok(nr::EVENT_CREATE, [0; 6]).0.unwrap();
    let (rec, iov) = (BASE + 0x2000, BASE + 0x2100);
    w.poke(BASE, b"abc");
    w.poke(BASE + 0x3800, &[0; 16]);
    let v: Vec<u8> = [BASE, 3].iter().flat_map(|x| x.to_le_bytes()).collect();
    w.poke(iov, &v);
    let words: Vec<u8> = [1u64, iov, 1, 0]
        .iter()
        .flat_map(|x: &u64| x.to_le_bytes())
        .collect();
    w.poke(rec, &words);
    w.ok(nr::SOCKET_WRITEV, [x, rec, 32, e, 0, 0]);
    y
}

/// A port with `n` events bound to it by keys 1..=n.
fn n_bound(w: &mut World, n: u64) -> (u64, Vec<u64>) {
    let p = w.ok(nr::PORT_CREATE, [0; 6]).0.unwrap();
    let events = (1..=n)
        .map(|key| {
            let e = w.ok(nr::EVENT_CREATE, [0; 6]).0.unwrap();
            w.ok(nr::PORT_BIND, [p, e, 1 << 24, key, 0, 0]);
            e
        })
        .collect();
    (p, events)
}

fn nscenarios() -> Vec<NScenario> {
    fn n(name: &'static str, setup: fn(&mut World) -> (usize, [u64; 6])) -> NScenario {
        NScenario {
            name,
            defer: false,
            setup,
        }
    }
    fn deferred(name: &'static str, setup: fn(&mut World) -> (usize, [u64; 6])) -> NScenario {
        NScenario {
            name,
            defer: true,
            setup,
        }
    }
    vec![
        n("nothing_close_bound_event", |w| {
            let (_, events) = n_bound(w, 3);
            (nr::HANDLE_CLOSE, [events[1], 0, 0, 0, 0, 0])
        }),
        n("nothing_close_channel_with_a_handle_queued", |w| {
            let (x, y) = w.pair(nr::CHANNEL_CREATE);
            let e = w.ok(nr::EVENT_CREATE, [0; 6]).0.unwrap();
            w.poke(BASE, &e.to_le_bytes());
            w.ok(nr::CHANNEL_WRITE, [x, BASE, 0, BASE, 1, 0]);
            (nr::HANDLE_CLOSE, [y, 0, 0, 0, 0, 0])
        }),
        n("nothing_close_port_with_bindings", |w| {
            let (p, _) = n_bound(w, 8);
            (nr::HANDLE_CLOSE, [p, 0, 0, 0, 0, 0])
        }),
        n("nothing_close_socket_with_rights_queued", |w| {
            let y = n_rights_queued(w);
            (nr::HANDLE_CLOSE, [y, 0, 0, 0, 0, 0])
        }),
        n("nothing_object_signals", |w| {
            let e = w.ok(nr::EVENT_CREATE, [0; 6]).0.unwrap();
            (nr::OBJECT_SIGNALS, [e, 0, 0, 0, 0, 0])
        }),
        n("nothing_object_signal_a_bound_event", |w| {
            let (_, events) = n_bound(w, 3);
            (nr::OBJECT_SIGNAL, [events[0], 0, 1 << 24, 0, 0, 0])
        }),
        n("nothing_object_signal_peer_bound", |w| {
            let (x, y) = w.pair(nr::CHANNEL_CREATE);
            let p = w.ok(nr::PORT_CREATE, [0; 6]).0.unwrap();
            w.ok(nr::PORT_BIND, [p, y, 1 << 24, 1, 0, 0]);
            (nr::OBJECT_SIGNAL_PEER, [x, 0, 1 << 24, 0, 0, 0])
        }),
        n("nothing_timer_cancel", |w| {
            let t = w.ok(nr::TIMER_CREATE, [0; 6]).0.unwrap();
            let rec: Vec<u8> = [
                abi::timer::CLOCK_MONOTONIC,
                1_000_000,
                0,
                abi::timer::SLACK_KEEP,
                0,
            ]
            .iter()
            .flat_map(|x| x.to_le_bytes())
            .collect();
            w.poke(BASE + 0x2000, &rec);
            w.ok(nr::TIMER_SET, [t, BASE + 0x2000, rec.len() as u64, 0, 0, 0]);
            let p = w.ok(nr::PORT_CREATE, [0; 6]).0.unwrap();
            w.ok(
                nr::PORT_BIND,
                [p, t, abi::signals::SIGNALED as u64, 1, 0, 0],
            );
            (nr::TIMER_CANCEL, [t, 0, 0, 0, 0, 0])
        }),
        n("nothing_interrupt_ack", |w| {
            let mut q = kcore::ipc::Quota::uncharged(&mut w.jobs);
            let (h, obj) =
                kcore::ipc::interrupt_object_create_in(&mut w.objs.cx(), &mut w.handles, 3, &mut q)
                    .unwrap();
            assert!(kcore::ipc::interrupt_fire(&mut w.objs.cx(), obj, 3));
            (nr::INTERRUPT_ACK, [h.0, 0, 0, 0, 0, 0])
        }),
        n("nothing_socket_read", |w| {
            let (_, y) = n_queued(w, 0, 100);
            (nr::SOCKET_READ, [y, BASE + 0x3800, 100, 0, 0, 0])
        }),
        deferred("nothing_socket_read_deferred", |w| {
            let (_, y) = n_queued(w, 0, 2000);
            (nr::SOCKET_READ, [y, BASE + 0x3800, 2000, 0, 0, 0])
        }),
        n("nothing_socket_read_with_rights_queued", |w| {
            let y = n_rights_queued(w);
            (nr::SOCKET_READ, [y, BASE + 0x3800, 16, 0, 0, 0])
        }),
        n("nothing_socket_readv_many_buffers", |w| {
            let (_, y) = n_queued(w, 0, 100);
            let bufs: Vec<(u64, u64)> = (0..40u64).map(|i| (i * 8, i % 3)).collect();
            n_readv(w, y, 0, &bufs)
        }),
        n("nothing_socket_readv", |w| {
            let (_, y) = n_queued(w, 0, 100);
            n_readv(w, y, 0, &[(0, 10), (64, 0), (128, 200)])
        }),
        deferred("nothing_socket_readv_deferred", |w| {
            let (_, y) = n_queued(w, 0, 2000);
            n_readv(w, y, 0, &[(0, 1500), (1600, 500)])
        }),
        n("nothing_socket_readv_peek", |w| {
            let (_, y) = n_queued(w, 0, 2000);
            n_readv(w, y, abi::socket_read_flags::PEEK, &[(0, 2000)])
        }),
        n("nothing_socket_readv_with_rights_queued", |w| {
            let y = n_rights_queued(w);
            n_readv(w, y, 0, &[(0, 16)])
        }),
        n("nothing_socket_readv_peek_with_rights_queued", |w| {
            let y = n_rights_queued(w);
            n_readv(w, y, abi::socket_read_flags::PEEK, &[(0, 16)])
        }),
        n("nothing_socket_shutdown", |w| {
            let (x, _) = n_queued(w, 0, 100);
            (
                nr::SOCKET_SHUTDOWN,
                [x, abi::socket_shutdown_how::BOTH, 0, 0, 0, 0],
            )
        }),
        // (WN8: a signal's delivery arms the binding of the thread's stop again)
        n("nothing_port_rearm", |w| {
            let (p, _) = n_bound(w, 3);
            (nr::PORT_REARM, [p, 2, 0, 0, 0, 0])
        }),
        n("nothing_port_unbind", |w| {
            let (p, _) = n_bound(w, 3);
            (nr::PORT_UNBIND, [p, 2, 0, 0, 0, 0])
        }),
        // (WN3 found a full-path poll refused for a port with more dead bindings than one prune removes: `events` closed leave the dead behind)
        n("nothing_port_unbind_with_many_dead", |w| {
            let p = w.ok(nr::PORT_CREATE, [0; 6]).0.unwrap();
            let e = w.ok(nr::EVENT_CREATE, [0; 6]).0.unwrap();
            w.ok(nr::PORT_BIND, [p, e, 1 << 24, 1, 0, 0]);
            for key in 2..=600u64 {
                let (x, y) = w.pair(nr::CHANNEL_CREATE);
                w.ok(nr::PORT_BIND, [p, y, 1 << 24, key, 0, 0]);
                w.ok(nr::HANDLE_CLOSE, [y, 0, 0, 0, 0, 0]);
                w.ok(nr::HANDLE_CLOSE, [x, 0, 0, 0, 0, 0]);
            }
            (nr::PORT_UNBIND, [p, 1, 0, 0, 0, 0])
        }),
    ]
}

/// The end of a call over a thread's own section: what died is handed to its cleanup (the collector's sweep is not a call's).
fn nothing_cleanup(w: &mut World) {
    while let Some(o) = w.objs.cx().take_cleanup() {
        match o {
            kcore::ipc::KObj::Vmo(id, _) => {
                let _ = w.vmos.release(&mut w.mm, &mut w.jobs, id.id);
            }
            kcore::ipc::KObj::Job(j) => {
                let _ = kcore::ipc::job_object_gone(&mut w.objs.cx(), &mut w.jobs, &j);
            }
            _ => {}
        }
    }
}

/// The wired source's `interrupt_ack`, as the kernel's dispatch makes it (the world has no vectors: `iodomain`'s scenarios have them).
fn n_ack(w: &mut World, h: u64) -> Reply {
    let mut objs = w.objs.cx();
    let (obj, _) = kcore::ipc::interrupt_kind_of(
        &objs,
        &w.handles,
        abi::Handle(h),
        abi::rights::Rights::MANAGE,
    )
    .map_err(|s| (s, None, None))?;
    let (_, claims) = kcore::ipc::interrupt_ack(&mut objs, obj).map_err(|s| (s, None, None))?;
    Ok((Some(claims), None))
}

fn nchild(name: &str, n: usize, persist: bool) {
    let sc = nscenarios()
        .into_iter()
        .find(|s| s.name == name)
        .expect("scenario");
    let mut w = world_with(1024);
    let (call, a) = (sc.setup)(&mut w);
    armed_cleanup(&mut w);
    w.defer_reads = sc.defer;
    let mut own = kcore::observe::Section::new_own().unwrap();
    std::mem::swap(&mut w.objs.sec, &mut *own);
    failalloc::set_persist(persist);
    start(n);
    arm();
    let r = if call == nr::INTERRUPT_ACK {
        n_ack(&mut w, a[0])
    } else {
        dispatch(&mut w, call, a)
    };
    nothing_cleanup(&mut w);
    let _ = disarm();
    failalloc::set_persist(false);
    let short = w.objs.cx().answer().gone_short();
    std::mem::swap(&mut w.objs.sec, &mut *own);
    assert!(
        r.is_ok(),
        "scenario {name}, failing allocation {n}: a call that makes nothing answered {r:?}"
    );
    assert_eq!(short, 0, "scenario {name}: a note found no room");
    w.defer_reads = false;
    armed_cleanup(&mut w);
    cleanup(&mut w);
    audit(&mut w).unwrap_or_else(|e| panic!("scenario {name}, failing allocation {n}: {e}"));
    baseline(&mut w).unwrap_or_else(|e| panic!("scenario {name}, failing allocation {n}: {e}"));
    failalloc::report_count();
}

#[test]
fn a_call_that_makes_nothing_never_answers_no_memory() {
    let names: Vec<&str> = nscenarios()
        .iter()
        .map(|s| s.name)
        .chain(nuscenarios().iter().map(|s| s.name))
        .collect();
    // (every allocation from the N-th on fails, as a heap that refuses does; then the N-th alone, so each allocation is refused with the rest given)
    for persist in [true, false] {
        let report = failalloc::Runner::from_env("child_entry")
            .site_crates(&["kcore::", "ksys::"])
            .persist(persist)
            .run(&names);
        for s in &report.summary {
            eprintln!("{s}");
        }
        assert!(
            report.findings.is_empty(),
            "{} failing allocations (persist {persist}):\n{}",
            report.findings.len(),
            report.findings.join("\n")
        );
    }
}

/// The `Nothing` calls over the process-table world (threads, processes, jobs, exceptions): as `uscenarios`, over the thread's own section, and
/// the call must succeed whatever fails (`class` is not read).
fn nuscenarios() -> Vec<UScenario> {
    fn n(
        name: &'static str,
        setup: fn(&mut UW) -> (UCall, u64),
        teardown: fn(&mut UW),
    ) -> UScenario {
        UScenario {
            name,
            created: false,
            setup,
            class: Class::Best,
            teardown,
        }
    }
    vec![
        n(
            "nothing_thread_suspend",
            |w| {
                let h = n_thread(w);
                (
                    |w, h| {
                        ksys::thread_suspend(&mut w.us, 1, 7, h, abi::suspend_flags::AT_USER)
                            .map(|_| ())
                    },
                    h,
                )
            },
            |w| {
                w.us.unregister_thread(5, &mut w.jobs);
            },
        ),
        n(
            "nothing_thread_resume",
            |w| {
                let h = n_thread(w);
                ksys::thread_suspend(&mut w.us, 1, 7, h, abi::suspend_flags::AT_USER).unwrap();
                (
                    |w, h| {
                        ksys::thread_resume(&mut w.us, 1, 7, h, abi::suspend_flags::AT_USER)
                            .map(|_| ())
                    },
                    h,
                )
            },
            |w| {
                w.us.unregister_thread(5, &mut w.jobs);
            },
        ),
        n(
            "nothing_process_suspend",
            |w| {
                (
                    |w, h| {
                        let procs = &w.us.shared.procs;
                        let objs = &mut kcore::ipc::Kobjs::new(&w.us.shared.reg, &mut w.us.sec);
                        ksys::stop_target(objs, procs, 1, abi::Handle(h), true).map(|_| ())
                    },
                    w.ph,
                )
            },
            |_| {},
        ),
        n(
            "nothing_process_resume",
            |w| {
                let h = w.ph;
                let procs = &w.us.shared.procs;
                let objs = &mut kcore::ipc::Kobjs::new(&w.us.shared.reg, &mut w.us.sec);
                ksys::stop_target(objs, procs, 1, abi::Handle(h), true).unwrap();
                (
                    |w, h| {
                        let procs = &w.us.shared.procs;
                        let objs = &mut kcore::ipc::Kobjs::new(&w.us.shared.reg, &mut w.us.sec);
                        ksys::stop_target(objs, procs, 1, abi::Handle(h), false).map(|_| ())
                    },
                    h,
                )
            },
            |_| {},
        ),
        n(
            "nothing_job_kill",
            |w| {
                let p = w.us.shared.procs.get(&1).unwrap();
                let h = kcore::ipc::job_object_create(
                    &mut kcore::ipc::Kobjs::new(&w.us.shared.reg, &mut w.us.sec),
                    p.handles.held_mut(),
                    kcore::job::JobId::ROOT,
                    abi::rights::Rights::JOB,
                    &mut PW::quota(&mut w.jobs),
                )
                .unwrap();
                (
                    |w, h| {
                        let h = abi::Handle(h);
                        let (reg, procs) = (&w.us.shared.reg, &w.us.shared.procs);
                        let (mut walk, _) = ksys::job_kill_begin(reg, procs, &mut w.jobs, 1, h)?;
                        while ksys::job_kill_next(reg, procs, &mut w.jobs, 1, h, &mut walk)
                            .is_some()
                        {}
                        Ok(())
                    },
                    h.0,
                )
            },
            |_| {},
        ),
        n(
            "nothing_exception_resume_retry",
            |w| {
                let eh = delivered(w);
                (|w, eh| n_resume(w, eh, abi::exception::RETRY), eh)
            },
            |w| exc_teardown(w, 5),
        ),
        n(
            "nothing_exception_resume_next",
            |w| {
                let eh = delivered(w);
                (|w, eh| n_resume(w, eh, abi::exception::NEXT), eh)
            },
            |w| exc_teardown(w, 5),
        ),
        n(
            "nothing_exception_resume_next_to_the_job",
            |w| {
                let eh = delivered_with_the_job(w);
                (|w, eh| n_resume(w, eh, abi::exception::NEXT), eh)
            },
            |w| exc_teardown(w, 5),
        ),
    ]
}

/// Thread 5 of process 2 with its object, and process 1's handle to it.
fn n_thread(w: &mut UW) -> u64 {
    let p1 = w.us.shared.procs.get(&1).unwrap();
    let (h, obj) = kcore::ipc::thread_object_create_in(
        &mut kcore::ipc::Kobjs::new(&w.us.shared.reg, &mut w.us.sec),
        p1.handles.held_mut(),
        2,
        &mut PW::quota(&mut w.jobs),
    )
    .unwrap();
    w.us.add_thread(5, 2, Some(obj)).unwrap();
    h.0
}

fn n_resume(w: &mut UW, eh: u64, how: u64) -> Result<(), abi::status::Status> {
    ksys::exception::exception_resume(&mut w.us, &mut w.jobs, 1, eh, how).map(|_| ())
}

fn nuchild(name: &str, n: usize, persist: bool) {
    let sc = nuscenarios()
        .into_iter()
        .find(|s| s.name == name)
        .expect("scenario");
    let mut w = uworld(sc.created);
    let (call, aux) = (sc.setup)(&mut w);
    w.cleanup();
    let mut own = kcore::observe::Section::new_own().unwrap();
    std::mem::swap(&mut w.us.sec, &mut *own);
    failalloc::set_persist(persist);
    start(n);
    arm();
    let r = call(&mut w, aux);
    w.cleanup();
    let _ = disarm();
    failalloc::set_persist(false);
    let short = w.us.objs().answer().gone_short();
    std::mem::swap(&mut w.us.sec, &mut *own);
    assert!(
        r.is_ok(),
        "scenario {name}, failing allocation {n}: a call that makes nothing answered {r:?}"
    );
    assert_eq!(short, 0, "scenario {name}: a note found no room");
    (sc.teardown)(&mut w);
    for p in w.us.shared.procs.values() {
        p.handles
            .held_mut()
            .drain(&mut kcore::ipc::Kobjs::new(&w.us.shared.reg, &mut w.us.sec));
    }
    w.cleanup();
    w.us.objs().sweep(&[]);
    w.cleanup();
    assert_eq!(
        w.us.reg.live(),
        0,
        "scenario {name}, failing allocation {n}: objects alive after every handle was closed"
    );
    failalloc::report_count();
}

/// What one run of `channel_call` with an armed heap came to.
#[derive(Debug, PartialEq)]
enum Called {
    Replied,
    /// Refused before the request was sent.
    NotSent,
    /// Kept: resumed with the heap back.
    Kept,
}

/// Process 1's call over `us`, through `f` with what a reply half takes.
fn call_take(w: &mut UW, call: &ksys::Call) -> ksys::Reply {
    let mut own = ksys::Spaces::one(&w.us.shared.procs, 1);
    let ksys::UserState { shared, sec, .. } = &mut w.us;
    let ksys::Shared { reg, procs, .. } = &**shared;
    let mut objs = kcore::ipc::Kobjs::new(reg, sec);
    let p = procs.get(&1).expect("process 1");
    let mut handles = ksys::Handles::new(&p.handles);
    ksys::channel_call_reply(
        &mut objs,
        &mut handles,
        (
            &mut own.of(1),
            &mut kcore::vmofam::Single::new(&mut w.mm, &mut w.vmos, &mut w.jobs),
        ),
        call,
        (|| false, || false, || false),
    )
}

/// The kernel's `call_reply` (`waits.rs`) from the wake on: a take refused for the section's room is followed by **one** refit, then the call is kept.
fn call_woken(w: &mut UW, call: &ksys::Call) -> ksys::Reply {
    loop {
        let r = call_take(w, call);
        if !w.us.sec.answer().take_refused() {
            return r;
        }
        w.us.sec.answer().clear_refused();
        if w.us.sec.fit_call(w.us.shared.reg.shared()).is_ok() {
            continue;
        }
        let objs = &mut kcore::ipc::Kobjs::new(&w.us.shared.reg, &mut w.us.sec);
        return ksys::channel_call_unroomed(objs, call, false)
            .expect("nothing else reads the reply");
    }
}

/// One `channel_call` whose caller's every allocation from the `n`-th on (`persist`; else the `n`-th alone) fails, from the send to the reply taken,
/// with the server reading and answering (two handles) with memory. Whether the failure was reached, and what the call came to.
fn call_with_the_nth_failing(n: usize, persist: bool) -> (bool, Called) {
    let mut w = uworld(false);
    let p = w.us.shared.procs.get(&1).unwrap();
    let (client, server) = kcore::ipc::channel_create_in(
        &mut kcore::ipc::Kobjs::new(&w.us.shared.reg, &mut w.us.sec),
        p.handles.held_mut(),
        &mut PW::quota(&mut w.jobs),
    )
    .unwrap();
    let events: Vec<abi::Handle> = (0..2)
        .map(|_| {
            kcore::ipc::event_create_in(
                &mut kcore::ipc::Kobjs::new(&w.us.shared.reg, &mut w.us.sec),
                p.handles.held_mut(),
                &mut PW::quota(&mut w.jobs),
            )
            .unwrap()
        })
        .collect();
    // (the record: eight bytes of request, the reply's bytes and handles beside it)
    w.record(&[
        REC + 0x100,
        0,
        8,
        REC + 0x200,
        REC + 0x300,
        64 | (4 << 32),
        1_000,
    ]);
    let a = [client.0, REC, 0, 0, 0, 0];
    let read = |w: &mut UW| {
        let p = w.us.shared.procs.get(&1).unwrap();
        kcore::ipc::channel_read_in(
            &mut kcore::ipc::Kobjs::new(&w.us.shared.reg, &mut w.us.sec),
            p.handles.held_mut(),
            server,
            64,
            4,
            &mut w.jobs,
        )
    };

    failalloc::set_persist(persist);
    start(n);
    arm();
    let sent = {
        let mut own = ksys::Spaces::one(&w.us.shared.procs, 1);
        let ksys::UserState { shared, sec, .. } = &mut w.us;
        let ksys::Shared { reg, procs, .. } = &**shared;
        let mut objs = kcore::ipc::Kobjs::new(reg, sec);
        let p = procs.get(&1).unwrap();
        let mut handles = ksys::Handles::new(&p.handles);
        ksys::channel_call_send(
            &mut objs,
            &mut handles,
            (
                &mut own.of(1),
                &mut kcore::vmofam::Single::new(&mut w.mm, &mut w.vmos, &mut w.jobs),
            ),
            (1, 1, None),
            a,
            || false,
        )
    };
    let made = disarm();
    let call = match sent {
        Ok(call) => call,
        Err(e) => {
            failalloc::set_persist(false);
            assert_eq!(e, abi::status::Status::NoMemory, "n={n}");
            assert!(read(&mut w).is_err(), "n={n}: the server saw nothing");
            return (made >= n, Called::NotSent);
        }
    };
    read(&mut w).expect("the server reads the one request");
    let p = w.us.shared.procs.get(&1).unwrap();
    kcore::ipc::channel_reply_in(
        &mut kcore::ipc::Kobjs::new(&w.us.shared.reg, &mut w.us.sec),
        p.handles.held_mut(),
        server,
        call.id,
        b"yes!",
        &events,
        &mut w.jobs,
        &mut |_, _| {},
    )
    .unwrap();
    // (the caller slept: its section gave its room back)
    w.us.sec.idle();
    arm();
    let r = call_woken(&mut w, &call);
    let made = disarm();
    failalloc::set_persist(false);
    assert!(read(&mut w).is_err(), "n={n}: never a second request");
    w.us.sec.fit_call(w.us.shared.reg.shared()).unwrap();
    let out = match r {
        Ok(r) => {
            assert_eq!(r, (Some(4), Some(2)), "n={n}");
            Called::Replied
        }
        Err((st, ..)) => {
            assert_eq!(st, abi::status::Status::NoMemory, "n={n}");
            assert!(call.kept.get(), "n={n}: a sent request is never lost");
            assert_eq!(
                call_take(&mut w, &call),
                Ok((Some(4), Some(2))),
                "n={n}: resumed"
            );
            Called::Kept
        }
    };
    (made >= n, out)
}

/// WN6 (acceptance): at every N a `channel_call` answers OK, or NO_MEMORY before its send, or NO_MEMORY with the call kept, whose reply is then
/// taken whole: never a lost request, never a second one.
#[test]
fn a_channel_call_short_of_memory_never_loses_or_repeats_its_request() {
    for persist in [true, false] {
        let mut seen = Vec::new();
        for n in 1.. {
            assert!(n < 500, "a call makes a bounded number of allocations");
            let (reached, out) = call_with_the_nth_failing(n, persist);
            if !reached {
                assert_eq!(out, Called::Replied);
                break;
            }
            seen.push(out);
        }
        assert!(
            seen.contains(&Called::NotSent),
            "persist {persist}: {seen:?}"
        );
        if persist {
            assert!(seen.contains(&Called::Kept), "{seen:?}");
        }
    }
}
