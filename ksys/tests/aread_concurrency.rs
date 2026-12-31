//! AVR2 (OD416, INVARIANTS AR1): read requests against the events that end their waits and against their close, under shuttle, **running the kernel's own code**: `ksys::aread::step`
//! (the first step, and the steps an ender hands over), `ksys::aread::close`, `ksys::pager::{pager_supply, pager_fail, pager_destroyed, end_waits}`, over the real pager object in
//! the real registry, the real index (`klock::waitlist`, `kcore::pager`), the real records and state word (`kcore::aread`), and the real page state (`kcore::aspace::Vmos` with a
//! pager VMO, and the job ledger). What is stood in for is the machine: the family's lock is one shuttle mutex over the store (`SharedMem`, a `MemAccess` that takes it at a
//! section's open and lets it go at its end, as the kernel's session does), and each thread has its own `HostEnv` over the shared registry.
//!
//! It needs the shuttle build of the kernel crates, in which every lock and atomic of `kcore` and `klock` is a shuttle point (a plain run compiles this file to nothing):
//!
//!   RUSTFLAGS="--cfg shuttle" cargo test -p ksys --release --test aread_concurrency --target-dir target/shuttle
//!
//! * **Steppers**: the creating calls' first steps of two requests on one page.
//! * **A supplier**: `pager_supply` of the page (the frames move, then the waits end, and each request it unlinked is stepped by it).
//! * **A failer**: `pager_fail` of the page, then the page is supplied after (a pager that failed a page and supplied it later).
//! * **A death**: the pager's last handle closes: its object is destroyed and `pager_destroyed` ends every wait it holds.
//! * **A closer** per request: `ksys::aread::close`, the destruction of the request's object.
//!
//! Checked at the end of every schedule: every request is freed exactly once (the stats' count of frees, and a ledger credited once: the job's usage is where it began), none is left
//! linked in the pager's index, a request nobody closed is complete (never pending for ever: a lost wake is a request left registered) with an outcome one of the events gave, and
//! after the owner's close the ledger is back. Negative controls (each must FAIL this test, `make os-models-futex-model`): `fault-aread-no-relook` (the registration's look at the
//! page under the family's lock is skipped: a lost wake), and the word's three (`fault-aread-complete-closed`, `fault-aread-register-closed`, `fault-aread-free-stepping`).
#![cfg(shuttle)]
use abi::status::Status;
use abi::Handle;
use kcore::aspace::{VmoRef, Vmos};
use kcore::job::JobsAt;
use kcore::job::{JobId, Jobs};
use kcore::object::ObjId;
use kcore::pager::Outcome;
use kcore::vmofam::{MemAccess, Sec};
use kcore::Mm;
use ksys::pager::{end_waits, pager_destroyed, pager_fail, pager_supply, Env, HostEnv};
use ksys::UserState;
use shuttle::sync::{Mutex, MutexGuard};
use shuttle::thread;
use std::sync::Arc;

mod common;
use common::aread_rig::*;
use common::FakeMem;

/// Everything the threads share: the store (the family's lock), the user state the ender calls take, the pager and the VMO's handles.
struct World {
    store: Mutex<Store>,
    us: Mutex<UserState>,
    jobs: Jobs,
    pager: u64,
    pobj: ObjId,
    vmo_h: u64,
    vmo: u64,
    src_h: u64,
    reqs: Vec<(u64, usize)>,
    tlb: Mutex<Tlb>,
}

struct Store {
    mm: Mm<FakeMem>,
    vmos: Vmos,
}

/// The kernel's session, in miniature: the family's section is the store's mutex, taken at the section's open and let go at its end. The job ledger is its own (shared) lock, as in
/// the kernel: a question of the ledger does not take the family's.
struct SharedMem<'a> {
    nodes: kcore::hold::UnlinkedNodes,
    store: &'a Mutex<Store>,
    held: Option<MutexGuard<'a, Store>>,
    jobs: Jobs,
    /// The store with no VMO in it (a `VmoRef` that names none gets its section).
    void: Vmos,
}

impl<'a> SharedMem<'a> {
    fn new(store: &'a Mutex<Store>, jobs: &Jobs) -> SharedMem<'a> {
        SharedMem {
            nodes: kcore::hold::UnlinkedNodes::default(),
            store,
            held: None,
            jobs: jobs.clone(),
            void: Vmos::default(),
        }
    }
    fn open(&mut self) -> Sec<'_, FakeMem> {
        // (a section is opened after the last one ended: the mutex is not taken twice)
        self.held = None;
        let g = self.store.lock().unwrap();
        let st: &mut Store = &mut *self.held.insert(g);
        Sec {
            mm: &mut st.mm,
            vmos: &mut st.vmos,
            jobs: &mut self.jobs,
        }
    }
}

impl MemAccess<FakeMem> for SharedMem<'_> {
    fn hold_nodes(&mut self) -> &mut dyn kcore::hold::HoldNodes {
        &mut self.nodes
    }
    fn fam_keyed(&mut self, r: VmoRef, _key: u64) -> Sec<'_, FakeMem> {
        // (the uid is compared as the kernel does: a VMO that is not the one `r` names is the empty store's)
        self.held = None;
        let g = self.store.lock().unwrap();
        let g = self.held.insert(g);
        let st: &mut Store = &mut **g;
        let live = r.id == 0 || st.vmos.uid(r.id) == Some(r.uid);
        Sec {
            mm: &mut st.mm,
            vmos: if live { &mut st.vmos } else { &mut self.void },
            jobs: &mut self.jobs,
        }
    }
    fn family_of(&mut self, _r: VmoRef) -> Sec<'_, FakeMem> {
        self.open()
    }
    fn uids(&mut self, n: u64) -> Result<u64, Status> {
        Ok(self.open().vmos.host_uids(n))
    }
    fn fresh(&mut self) -> Result<Sec<'_, FakeMem>, Status> {
        Ok(self.open())
    }
    fn jobs(&mut self) -> &Jobs {
        self.jobs.ledger()
    }
    fn ledger(&mut self) -> &mut dyn kcore::job::JobsAt {
        &mut self.jobs
    }
    fn end(&mut self) {
        self.held = None;
    }
    fn mm(&mut self) -> &mut Mm<FakeMem> {
        self.open();
        &mut self.held.as_mut().unwrap().mm
    }
    fn jobs_mm(&mut self) -> (&mut dyn kcore::job::JobsAt, &mut Mm<FakeMem>) {
        self.held = None;
        let g = self.store.lock().unwrap();
        let st: &mut Store = &mut **self.held.insert(g);
        (&mut self.jobs, &mut st.mm)
    }
    fn transit(&mut self, _delta: i64) {}
    fn notices(&mut self) -> Option<Sec<'_, FakeMem>> {
        // (the store's consumer pop: the one family, when it owes a note or a notice)
        let due = self.store.lock().unwrap().vmos.has_notices();
        if due {
            Some(self.open())
        } else {
            None
        }
    }
    fn reclaimable(&mut self) -> Option<Sec<'_, FakeMem>> {
        None
    }
    fn swappable(&mut self) -> Option<Sec<'_, FakeMem>> {
        None
    }
}

/// A world of `n` requests of the pager VMO's page 0 (4 pages, one page each read), made and not yet stepped: the store, the user state, and the handles.
fn world(n: usize) -> (World, kcore::job::Usage) {
    let mut w = common::aread_rig::world();
    let (vmo, vh) = w.pager_vmo(4);
    let src_h = w.anon(1, 0x77).1;
    let rj = w.rj.1;
    // (the root job's usage before any request: what the closes bring it back to, but for the objects, whose handles stay open)
    let u0 = w.jobs.usage(JobId::ROOT).unwrap();
    let reqs: Vec<(u64, usize)> = (0..n)
        .map(|_| w.create_only([vh, 0, 8, rj, 0, 0]).unwrap())
        .collect();
    let W {
        mm,
        vmos,
        jobs,
        us,
        pager,
        pobj,
        _serial,
        ..
    } = w;
    // (the rig's serial lock is let go at once: shuttle abandons a failed execution without unwinding, which would leave it held; the tests take `SERIAL` below, outside the execution)
    drop(_serial);
    (
        World {
            store: Mutex::new(Store { mm, vmos }),
            us: Mutex::new(us),
            jobs,
            pager,
            pobj,
            vmo_h: vh,
            vmo,
            src_h,
            reqs,
            tlb: Mutex::new(Tlb),
        },
        u0,
    )
}

impl World {
    fn env(&self) -> HostEnv {
        HostEnv::new(&self.us.lock().unwrap(), &self.jobs)
    }
    /// The steps an ender handed over, run by it (each may hand over more).
    fn steps(&self, env: &mut HostEnv, mem: &mut SharedMem<'_>) {
        loop {
            let v = env.take_steps();
            if v.is_empty() {
                return;
            }
            for addr in v {
                ksys::aread::step_ended(env, mem, &[addr]);
            }
        }
    }
    /// The creating call's first step of request `i` (its record is its creator's).
    fn first(&self, i: usize) {
        let mut env = self.env();
        let mut mem = SharedMem::new(&self.store, &self.jobs);
        ksys::aread::first_step(&mut env, &mut mem, self.reqs[i].1, true);
        mem.end();
        self.steps(&mut env, &mut mem);
    }
    /// `pager_supply` of page 0, then the steps of the requests it unlinked.
    fn supply(&self) {
        let mut env = self.env();
        let mut mem = SharedMem::new(&self.store, &self.jobs);
        let (ending, r) = {
            let mut us = self.us.lock().unwrap();
            let mut every = ksys::Spaces::every(&us.shared.procs).unwrap();
            pager_supply(
                &mut us,
                &mut every,
                &mut mem,
                &mut *self.tlb.lock().unwrap(),
                1,
                [self.pager, self.vmo_h, 0, PAGE, self.src_h, 0],
            )
        };
        // (the pager's death or the VMO's release may have come first: the handle or the VMO is gone, and the supply is refused)
        assert!(
            r.is_ok()
                || matches!(
                    r,
                    Err(Status::BadHandle | Status::PeerClosed | Status::InvalidArgs)
                ),
            "the supply of the page: {r:?}"
        );
        if let Some(e) = ending {
            end_waits(&mut env, &e);
        }
        self.steps(&mut env, &mut mem);
    }
    /// `pager_fail` of page 0, then the steps of the requests it unlinked.
    fn fail(&self) {
        let mut env = self.env();
        let mut mem = SharedMem::new(&self.store, &self.jobs);
        {
            let mut us = self.us.lock().unwrap();
            let _ = pager_fail(
                &mut us,
                &mut mem,
                &mut env,
                1,
                [
                    self.pager,
                    self.vmo_h,
                    0,
                    PAGE,
                    Status::TimedOut.code() as i64 as u64,
                    0,
                ],
            );
        }
        self.steps(&mut env, &mut mem);
    }
    /// The pager's last handle closes: the object is destroyed and every wait it holds ends PEER_CLOSED; the steps of the requests it ended run.
    fn death(&self) {
        let mut env = self.env();
        let mut mem = SharedMem::new(&self.store, &self.jobs);
        let bodies = {
            let mut us = self.us.lock().unwrap();
            let us = &mut *us;
            let p = us.shared.procs.get(&1).unwrap();
            p.handles
                .held_mut()
                .close(
                    &mut kcore::ipc::Kobjs::new(&us.shared.reg, &mut us.sec),
                    Handle(self.pager),
                )
                .unwrap();
            let _ = p;
            us.objs().take_cleanups()
        };
        for obj in bodies {
            if let kcore::ipc::KObj::Pager(mut b) = obj {
                let end = pager_destroyed(&mut env, &mut mem, &mut b);
                env.close_end(end);
            }
        }
        self.steps(&mut env, &mut mem);
    }
    /// The pager VMO's last reference goes (`Vmos::release`: it leaves a note), and the memory worker's notice work takes the note and ends the waits for the VMO's pages BAD_HANDLE.
    fn release(&self) {
        {
            let mut st = self.store.lock().unwrap();
            let st = &mut *st;
            let mut jobs = self.jobs.clone();
            st.vmos.release(&mut st.mm, &mut jobs, self.vmo).unwrap();
        }
        let mut env = self.env();
        let mut mem = SharedMem::new(&self.store, &self.jobs);
        while ksys::pager::pager_send_notice(&mut env, &mut mem) {}
        mem.end();
        self.steps(&mut env, &mut mem);
    }
    /// The destruction of request `i`'s object (its handle was closed): AR1's close.
    fn close(&self, i: usize) {
        let mut env = self.env();
        ksys::aread::close(&mut env, self.reqs[i].1);
    }
}

/// The tests of this file share the rig's global counters: one runs at a time, the lock held outside shuttle's executions.
static SERIAL: std::sync::Mutex<()> = std::sync::Mutex::new(());

fn explore(f: impl Fn() + Send + Sync + 'static) {
    let _one = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    klock::aslock::shuttle_threads(|| usize::from(shuttle::thread::current().id()));
    let n = 1500;
    let f = Arc::new(f);
    let g = f.clone();
    shuttle::check_random(move || f(), n);
    shuttle::check_pct(move || g(), n, 3);
}

type Ender = Box<dyn FnOnce(&World) + Send>;

fn run(w: &Arc<World>, steppers: &[usize], enders: Vec<Ender>, closers: &[usize]) {
    let mut hs = vec![];
    for &i in steppers {
        let w = w.clone();
        hs.push(thread::spawn(move || w.first(i)));
    }
    for e in enders {
        let w = w.clone();
        hs.push(thread::spawn(move || e(&w)));
    }
    for &i in closers {
        let w = w.clone();
        hs.push(thread::spawn(move || w.close(i)));
    }
    for h in hs {
        h.join().unwrap();
    }
}

fn code(s: Status) -> Outcome {
    Err(s)
}

/// The end of a schedule, in a world where the requests in `closed` were closed (the others are the owner's, closed now): each is complete with an outcome from `outcomes` (a request
/// nobody closed), none is linked in the pager's index, and the ledger is where it began (every credit made once: a request freed twice credits twice and fails here).
fn check(w: &Arc<World>, closed: &[bool], outcomes: &[Outcome], jobs0: kcore::job::Usage) {
    let mut env = w.env();
    // (the pager's object may be gone: nothing of it is linked then, the destroyer ended its nodes)
    let left = kcore::ipc::with_pager(env.reg(), w.pobj, |p| {
        let mut c = 0usize;
        env.list(&mut p.waiters, &mut |l| c = kcore::pager::count(l));
        c
    });
    // (only the open requests' words: a request that was closed is freed by then, and its record is not read again, which an allocator that scribbles freed memory shows)
    let states: Vec<_> = w
        .reqs
        .iter()
        .enumerate()
        .map(|(i, r)| (!closed[i]).then(|| klock::waitlist::req_at(r.1).word().state()))
        .collect();
    assert_eq!(
        left.unwrap_or(0),
        0,
        "a node is left in the index: states {states:?}"
    );
    let base = ksys_stats_freed();
    // (the ledger, after the threads: the requests' buffers are the queued data the open ones hold, to the byte; the kernel bytes are not compared with the start, which a supply and a
    // pager's death move, but by what the owners' closes bring back)
    let mid = w.jobs.usage(JobId::ROOT).unwrap();
    let open = closed.iter().filter(|c| !**c).count() as u64;
    assert_eq!(
        mid.ipc_bytes - jobs0.ipc_bytes,
        open * kcore::aread::buffer_bytes(8),
        "the queued data charged is the open requests' buffers, to the byte (a credit made twice or not at all shows here)"
    );
    for (i, &(_, addr)) in w.reqs.iter().enumerate() {
        if closed[i] {
            continue;
        }
        let rq = klock::waitlist::req_at(addr);
        assert!(
            rq.is_complete(),
            "request {i} is left pending (a lost wake): state {}",
            rq.word().state()
        );
        let got = rq.outcome().unwrap();
        assert!(
            outcomes.iter().any(|o| *o == got),
            "request {i}: outcome {got:?} is not one the events gave"
        );
    }
    for (i, _) in w.reqs.iter().enumerate() {
        if !closed[i] {
            // (the owner's close of a complete request frees it)
            w.close(i);
        }
    }
    assert_eq!(
        ksys_stats_freed() - base,
        open,
        "the owners' closes freed their requests once each"
    );
    let used = w.jobs.usage(JobId::ROOT).unwrap();
    assert_eq!(used.ipc_bytes, jobs0.ipc_bytes, "queued data credited once");
    assert_eq!(
        mid.kernel_bytes - used.kernel_bytes,
        open * kcore::aread::record_bytes(),
        "the owners' closes credited the records' kernel bytes once each"
    );
}

fn ksys_stats_freed() -> u64 {
    kcore::aread::stats::read(3)
}

fn once(n: usize, body: impl Fn(&Arc<World>, kcore::job::Usage)) {
    let (w, u0) = world(n);
    let w = Arc::new(w);
    body(&w, u0);
}

fn ok() -> Outcome {
    Ok(())
}

/// Two requests on one page, a supplier: both end `OK`, however the first steps and the supply interleave (and a registration that does not look again loses the wake).
#[test]
#[cfg_attr(miri, ignore = "shuttle's coroutine stacks do not run under Miri")]
fn two_requests_on_one_page_and_a_supplier() {
    explore(|| {
        once(2, |w, u0| {
            run(w, &[0, 1], vec![Box::new(|w| w.supply())], &[]);
            check(w, &[false, false], &[ok()], u0);
        });
    });
}

/// The page is failed, then supplied: each request ends with the failure or `OK`, never pending.
#[test]
#[cfg_attr(miri, ignore = "shuttle's coroutine stacks do not run under Miri")]
fn a_failed_page_then_supplied() {
    explore(|| {
        once(2, |w, u0| {
            run(
                w,
                &[0, 1],
                vec![Box::new(|w| {
                    w.fail();
                    w.supply();
                })],
                &[],
            );
            check(w, &[false, false], &[ok(), code(Status::TimedOut)], u0);
        });
    });
}

/// The pager dies: each request ends `PEER_CLOSED`.
#[test]
#[cfg_attr(miri, ignore = "shuttle's coroutine stacks do not run under Miri")]
fn a_pager_death() {
    explore(|| {
        once(2, |w, u0| {
            run(w, &[0, 1], vec![Box::new(|w| w.death())], &[]);
            check(w, &[false, false], &[code(Status::PeerClosed)], u0);
        });
    });
}

/// Two requests, a supplier and a closer of each: each is freed once, none stays linked.
#[test]
#[cfg_attr(miri, ignore = "shuttle's coroutine stacks do not run under Miri")]
fn closers_against_a_supplier() {
    explore(|| {
        once(2, |w, u0| {
            run(w, &[0, 1], vec![Box::new(|w| w.supply())], &[0, 1]);
            check(w, &[true, true], &[], u0);
        });
    });
}

/// A supplier, a failer, a death and a closer of one of two requests: the closed one is freed once, the other ends with an outcome one of the events gave.
#[test]
#[cfg_attr(miri, ignore = "shuttle's coroutine stacks do not run under Miri")]
fn every_ender_and_a_closer() {
    explore(|| {
        once(2, |w, u0| {
            run(
                w,
                &[0, 1],
                vec![
                    Box::new(|w| {
                        w.fail();
                        w.supply();
                    }),
                    Box::new(|w| w.death()),
                ],
                &[0],
            );
            check(
                w,
                &[true, false],
                &[ok(), code(Status::TimedOut), code(Status::PeerClosed)],
                u0,
            );
        });
    });
}

/// A closer against the pager's death: the closer finds the pager gone, or the destroyer finds the request closed: freed once either way.
#[test]
#[cfg_attr(miri, ignore = "shuttle's coroutine stacks do not run under Miri")]
fn a_closer_against_the_death() {
    explore(|| {
        once(2, |w, u0| {
            run(w, &[0, 1], vec![Box::new(|w| w.death())], &[0, 1]);
            check(w, &[true, true], &[], u0);
        });
    });
}

/// No event at all: the requests wait for ever for a page nobody supplies, and the only end is the closer's. Each is freed once whether the close came before the first step's
/// registration (the stepper frees), after it (the closer unlinks it), or in between.
#[test]
#[cfg_attr(miri, ignore = "shuttle's coroutine stacks do not run under Miri")]
fn closers_alone() {
    explore(|| {
        once(2, |w, u0| {
            run(w, &[0, 1], vec![], &[0, 1]);
            check(w, &[true, true], &[], u0);
        });
    });
}

/// The pager VMO's last reference goes (the gone note, taken by the notice work) against the first steps and a supplier: each request ends `OK` (supplied first) or `BAD_HANDLE`
/// (the VMO went first), never pending: the registration looks at the page under the pager's `OBJ`, and the end of the range takes the same `OBJ`.
#[test]
#[cfg_attr(miri, ignore = "shuttle's coroutine stacks do not run under Miri")]
fn a_vmo_release_against_steppers_and_a_supplier() {
    explore(|| {
        once(2, |w, u0| {
            run(
                w,
                &[0, 1],
                vec![Box::new(|w| w.supply()), Box::new(|w| w.release())],
                &[],
            );
            check(w, &[false, false], &[ok(), code(Status::BadHandle)], u0);
        });
    });
}
