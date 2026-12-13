//! IPF2: a port's waiters (best priority, then most recent first), its wake rule and its concurrency limit, against a reference written from the W-SPEC
//! amendment of 2026-12-04, item 4, over random schedules.
//!
//! The reference keeps, per port, the packets queued, the waiters as (priority, order of filing) and the set of threads that are counted: the ones
//! associated with it and not blocked, and the ones woken and yet to take. The real side is `kcore::ipc` ports and `kcore::portwait`'s hooks, driven as
//! the kernel drives them: a call leaves its own association, asks to take, takes, and files itself when there is nothing for it; a thread blocks and
//! is woken (the scheduler's hooks, then the drain of what they marked); waiters give up, woken threads leave without taking, priorities change
//! (refile), threads exit. After **every** step the threads woken, and every port's running count, are the reference's.
//!
//! Negative control (must fail): `IPF2_MODEL_FIFO=1` makes the reference wake the oldest waiter of the best priority.

use abi::Handle;
use kcore::handle::HandleTable;
use kcore::ipc::{self, KOwned};
use kcore::job::{JobId, Jobs, Limits, Payer};
use kcore::object::ObjId;
use kcore::observe::Via;
use kcore::portwait::{Assoc, PortHooks};
use std::collections::{BTreeMap, BTreeSet, VecDeque};

const THREADS: u64 = 7;
const LIMITS: [u32; 4] = [0, 1, 2, 3];

struct Rng(u64);
impl Rng {
    fn below(&mut self, n: u64) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0 % n
    }
}

#[derive(Default)]
struct RefPort {
    limit: u32,
    ready: usize,
    inflight: u32,
    /// Waiter: (priority, filing order) to thread.
    waiters: BTreeMap<(u8, u64), u64>,
    running: u32,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum State {
    /// Running user code, not blocked.
    Free,
    /// Blocked on something that is no port.
    Blocked,
    /// Filed on a port's waiters, asleep.
    Waiting(usize),
}

struct RefThread {
    state: State,
    prio: u8,
    assoc: Option<usize>,
    /// The port whose unit is held for a take in progress.
    held: Option<usize>,
}

struct Reference {
    ports: Vec<RefPort>,
    threads: Vec<RefThread>,
    seq: u64,
    woken: VecDeque<(u64, usize)>,
    fifo: bool,
}

impl Reference {
    fn rule(&mut self, p: usize) {
        loop {
            let q = &mut self.ports[p];
            if q.ready <= q.inflight as usize || q.waiters.is_empty() {
                return;
            }
            if q.limit != 0 && q.running >= q.limit {
                return;
            }
            let best = q.waiters.keys().next_back().unwrap().0;
            let key = if self.fifo {
                *q.waiters.range((best, 0)..).next().unwrap().0
            } else {
                *q.waiters.keys().next_back().unwrap()
            };
            let t = q.waiters.remove(&key).unwrap();
            q.inflight += 1;
            if q.limit != 0 {
                q.running += 1;
            }
            self.woken.push_back((t, p));
        }
    }

    /// The thread blocks: every unit it has goes back, and each port's rule runs.
    fn uncount(&mut self, t: u64) {
        let th = &self.threads[t as usize];
        let ports = [th.assoc, th.held];
        for p in ports.into_iter().flatten() {
            // (a port with no limit counts nothing: a claimant that blocks only has its rule run)
            if self.ports[p].limit != 0 {
                self.ports[p].running -= 1;
            }
        }
        for p in ports.into_iter().flatten() {
            self.rule(p);
        }
    }

    fn count(&mut self, t: u64) {
        let th = &self.threads[t as usize];
        for p in [th.assoc, th.held].into_iter().flatten() {
            if self.ports[p].limit != 0 {
                self.ports[p].running += 1;
            }
        }
    }

    /// The thread waits on its port again: its unit goes back, and the rule runs only after it has asked to take.
    fn leave(&mut self, t: u64) {
        if let Some(p) = self.threads[t as usize].assoc.take() {
            self.ports[p].running -= 1;
        }
    }
}

struct World {
    reg: KOwned,
    table: HandleTable,
    jobs: Jobs,
    job: JobId,
    ports: Vec<(Handle, ObjId)>,
    hooks: std::sync::Arc<PortHooks>,
    assoc: Vec<Assoc>,
    recs: Vec<u32>,
    /// Threads the registry's answers named, in order.
    woken: VecDeque<u64>,
    r: Reference,
    cov: Coverage,
}

#[derive(Default, Debug)]
struct Coverage {
    wakes: u64,
    at_limit: u64,
    refiles: u64,
    gave_back: u64,
    hook_wakes: u64,
    over_limit: u64,
    blocked_holding: u64,
}

impl World {
    fn new(seed: u64) -> World {
        let mut jobs = Jobs::new();
        let job = jobs.create(JobId::ROOT, Limits::UNLIMITED).unwrap();
        let mut reg = KOwned::new();
        reg.cx().obs_enable().unwrap();
        let mut table = HandleTable::new(64);
        let mut ports = Vec::new();
        let mut ref_ports = Vec::new();
        for (i, &limit) in LIMITS.iter().enumerate() {
            let mut q = ipc::Quota::new(&mut jobs, Payer::unpoliced(job));
            let h = ipc::port_create_limit_in(&mut reg.cx(), &mut table, &mut q, limit).unwrap();
            let id = table.get(h).unwrap().obj;
            assert_eq!(reg.reg.port_limit(id), Some(limit), "port {i}");
            ports.push((h, id));
            ref_ports.push(RefPort {
                limit,
                ..RefPort::default()
            });
        }
        let hooks = std::sync::Arc::new(PortHooks::new(reg.reg.port_gates(), 1));
        let mut recs = vec![0];
        let mut assoc = vec![Assoc::new()];
        let mut threads = vec![RefThread {
            state: State::Free,
            prio: 0,
            assoc: None,
            held: None,
        }];
        for t in 1..=THREADS {
            reg.cx().obs_admit(t).unwrap();
            recs.push(reg.reg.obs_rec_of(t).unwrap());
            assoc.push(Assoc::new());
            threads.push(RefThread {
                state: State::Free,
                prio: 1 + (seed + t) as u8 % 3,
                assoc: None,
                held: None,
            });
        }
        World {
            reg,
            table,
            jobs,
            job,
            ports,
            hooks,
            assoc,
            recs,
            woken: VecDeque::new(),
            r: Reference {
                ports: ref_ports,
                threads,
                seq: 0,
                woken: VecDeque::new(),
                fifo: std::env::var_os("IPF2_MODEL_FIFO").is_some(),
            },
            cov: Coverage::default(),
        }
    }

    /// The end of a section: the answer's wakes.
    fn commit(&mut self) {
        let n = self.reg.cx().take_notify();
        for sl in n.threads.slices() {
            self.woken.extend(sl.iter().copied());
        }
        self.reg.cx().recycle_notify(n);
    }

    /// What the scheduler's hooks marked is drained (after the switch, no lock held).
    fn drain(&mut self) {
        while let Some(index) = self.hooks.take_marked(0) {
            self.reg.cx().view().port_drain(index);
            self.cov.hook_wakes += 1;
            self.commit();
        }
    }

    fn block(&mut self, t: u64) {
        self.hooks.blocked(0, &self.assoc[t as usize]);
        self.r.uncount(t);
        self.drain();
    }

    fn unblock(&mut self, t: u64) {
        self.hooks.woken(&self.assoc[t as usize]);
        self.r.count(t);
    }

    /// Thread `t` asks port `p` for one item, as `port_wait` does after its own association is left: it takes one and goes on, or files itself
    /// and sleeps.
    fn take(&mut self, rng: &mut Rng, t: u64, p: usize, granted: bool) {
        let (h, id) = self.ports[p];
        let limit = self.r.ports[p].limit;
        let admitted = self
            .reg
            .cx()
            .view()
            .port_admit(id, granted, &self.assoc[t as usize]);
        let room = limit == 0 || granted || self.r.ports[p].running < limit;
        assert_eq!(admitted, room, "thread {t} admitted at port {p}");
        if !room {
            self.cov.at_limit += 1;
        } else if limit != 0 || granted {
            if !granted {
                self.r.ports[p].running += 1;
                self.r.threads[t as usize].held = Some(p);
            }
            // (the take, or its copy, blocks: a page the pager brings)
            if rng.below(8) == 0 {
                self.cov.blocked_holding += 1;
                self.block(t);
                self.unblock(t);
            }
        }
        let got = admitted
            && ipc::port_poll_one_in(&mut self.reg.cx(), &self.table, h, &mut self.jobs, true)
                .unwrap()
                .is_some();
        let had = room && self.r.ports[p].ready > 0;
        assert_eq!(got, had, "thread {t} takes from port {p}");
        self.reg
            .cx()
            .view()
            .port_finish(id, &self.assoc[t as usize], granted, admitted, got);
        // (the reference's one step)
        let held = self.r.threads[t as usize].held.take();
        if got {
            self.r.ports[p].ready -= 1;
            if limit != 0 {
                assert_eq!(held, Some(p));
                let old = self.r.threads[t as usize].assoc.replace(p);
                if let Some(q) = old {
                    self.r.ports[q].running -= 1;
                    self.r.rule(q);
                }
            }
        } else if held.is_some() && limit != 0 {
            self.r.ports[p].running -= 1;
        }
        self.r.rule(p);
        self.commit();
        if got {
            self.r.threads[t as usize].state = State::Free;
            return;
        }
        let prio = self.r.threads[t as usize].prio;
        let rec = self.recs[t as usize];
        assert!(self
            .reg
            .cx()
            .view()
            .port_waiter_register(rec, id, Via::NONE, || prio)
            .unwrap());
        self.r.seq += 1;
        self.r.ports[p].waiters.insert((prio, self.r.seq), t);
        self.r.threads[t as usize].state = State::Waiting(p);
        self.r.rule(p);
        self.commit();
        self.block(t);
    }

    /// The registry's wakes are the reference's, and each woken thread runs: it takes (or, sometimes, gives its wake back).
    fn run_woken(&mut self, rng: &mut Rng, what: &str) {
        loop {
            let real: BTreeSet<u64> = self.woken.iter().copied().collect();
            let model: BTreeSet<u64> = self.r.woken.iter().map(|w| w.0).collect();
            assert_eq!(real, model, "{what}: the threads woken");
            assert_eq!(real.len(), self.woken.len(), "{what}: woken twice");
            let Some((t, p)) = self.r.woken.pop_front() else {
                return;
            };
            self.woken.retain(|&w| w != t);
            self.cov.wakes += 1;
            self.r.threads[t as usize].state = State::Free;
            self.unblock(t);
            let rec = self.recs[t as usize];
            let (_, id) = self.ports[p];
            assert!(
                self.reg
                    .cx()
                    .view()
                    .port_waiter_leave(rec, &self.assoc[t as usize]),
                "{what}: thread {t} was woken by the port, so it holds its grant"
            );
            // (it runs: it claims no item; with a limit its unit is held)
            self.r.ports[p].inflight -= 1;
            self.r.threads[t as usize].held = Some(p);
            if rng.below(8) == 0 {
                // (it blocks before it polls: a wait for memory)
                self.cov.blocked_holding += 1;
                self.block(t);
                self.unblock(t);
            }
            if rng.below(8) == 0 {
                // (a timeout or a kill that raced the wake: the grant goes back, the port wakes another)
                self.cov.gave_back += 1;
                self.reg
                    .cx()
                    .view()
                    .port_finish(id, &self.assoc[t as usize], true, true, false);
                if self.r.threads[t as usize].held.take().is_some() && self.r.ports[p].limit != 0 {
                    self.r.ports[p].running -= 1;
                }
                self.r.rule(p);
                self.commit();
            } else {
                self.take(rng, t, p, true);
            }
        }
    }

    fn step(&mut self, rng: &mut Rng) -> String {
        let t = 1 + rng.below(THREADS);
        let p = rng.below(LIMITS.len() as u64) as usize;
        let state = self.r.threads[t as usize].state;
        let what;
        match (rng.below(10), state) {
            (0 | 1, _) => {
                let (h, _) = self.ports[p];
                ipc::port_queue_in(
                    &mut self.reg.cx(),
                    &self.table,
                    h,
                    t,
                    [0; 32],
                    &mut self.jobs,
                )
                .unwrap();
                self.r.ports[p].ready += 1;
                self.r.rule(p);
                self.commit();
                what = format!("queue on port {p}");
            }
            (2..=4, State::Free) => {
                what = format!("thread {t} waits on port {p}");
                if self.r.threads[t as usize].assoc == Some(p) {
                    self.reg.cx().view().port_leave(&self.assoc[t as usize]);
                    self.r.leave(t);
                    self.commit();
                }
                self.take(rng, t, p, false);
            }
            (5, State::Free) => {
                what = format!("thread {t} blocks");
                self.r.threads[t as usize].state = State::Blocked;
                self.block(t);
            }
            (5 | 6, State::Blocked) => {
                what = format!("thread {t} runs again");
                self.r.threads[t as usize].state = State::Free;
                self.unblock(t);
            }
            (6, State::Waiting(q)) => {
                what = format!("thread {t} gives up its wait on port {q}");
                let rec = self.recs[t as usize];
                assert!(
                    !self
                        .reg
                        .cx()
                        .view()
                        .port_waiter_leave(rec, &self.assoc[t as usize]),
                    "{what}"
                );
                self.r.ports[q].waiters.retain(|_, &mut w| w != t);
                self.r.threads[t as usize].state = State::Free;
                self.unblock(t);
            }
            (7, _) => {
                let prio = 1 + rng.below(3) as u8;
                what = format!("thread {t} takes priority {prio}");
                let old = std::mem::replace(&mut self.r.threads[t as usize].prio, prio);
                let rec = self.recs[t as usize];
                self.reg.cx().view().port_refile(rec, || prio);
                if let State::Waiting(q) = state {
                    if old != prio {
                        self.cov.refiles += 1;
                        self.r.ports[q].waiters.retain(|_, &mut w| w != t);
                        self.r.seq += 1;
                        self.r.ports[q].waiters.insert((prio, self.r.seq), t);
                    }
                }
                self.commit();
            }
            (8, State::Free | State::Blocked) if rng.below(4) == 0 => {
                what = format!("thread {t} exits (and another takes its place)");
                self.hooks.exited(0, &self.assoc[t as usize]);
                if state == State::Free {
                    self.r.uncount(t);
                }
                self.r.threads[t as usize].assoc = None;
                self.r.threads[t as usize].state = State::Free;
                self.drain();
            }
            _ => what = String::new(),
        }
        self.run_woken(rng, &what);
        for (i, &(_, id)) in self.ports.iter().enumerate() {
            let real = self.reg.reg.port_running(id).unwrap();
            assert_eq!(
                real, self.r.ports[i].running,
                "{what}: port {i}'s running count"
            );
            if self.r.ports[i].limit != 0 && real > self.r.ports[i].limit {
                self.cov.over_limit += 1;
            }
        }
        self.reg
            .reg
            .obs_audit()
            .unwrap_or_else(|e| panic!("{what}: {e}"));
        what
    }
}

#[test]
fn a_ports_waiters_and_running_count_are_the_references() {
    let mut total = Coverage::default();
    for seed in 1..=300u64 {
        let mut rng = Rng(seed.wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1);
        let mut w = World::new(seed);
        let mut log = Vec::new();
        for _ in 0..400 {
            let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| w.step(&mut rng)));
            match r {
                Ok(s) => log.push(s),
                Err(e) => {
                    for l in log.iter().rev().take(20).rev() {
                        eprintln!("  {l}");
                    }
                    eprintln!("seed {seed}");
                    std::panic::resume_unwind(e);
                }
            }
        }
        total.wakes += w.cov.wakes;
        total.at_limit += w.cov.at_limit;
        total.refiles += w.cov.refiles;
        total.gave_back += w.cov.gave_back;
        total.hook_wakes += w.cov.hook_wakes;
        total.over_limit += w.cov.over_limit;
        total.blocked_holding += w.cov.blocked_holding;
    }
    assert!(
        total.wakes > 1000
            && total.at_limit > 100
            && total.refiles > 100
            && total.gave_back > 100
            && total.hook_wakes > 100
            && total.over_limit > 0
            && total.blocked_holding > 100,
        "the walk did not reach every case: {total:?}"
    );
}

/// A worker that comes back to wait keeps its place (W-SPEC item 4: it gives its own unit up and takes the next item itself): with a limit of one, a
/// second worker filed and packets queued, the leave wakes nobody, the first is admitted again and the second stays asleep.
#[test]
fn a_returning_worker_takes_the_next_item_itself() {
    let mut w = World::new(1);
    let limit_one = 1;
    let (h, id) = w.ports[limit_one];
    for n in 0..5 {
        ipc::port_queue_in(&mut w.reg.cx(), &w.table, h, n, [0; 32], &mut w.jobs).unwrap();
    }
    let take = |w: &mut World| {
        let mut cx = w.reg.cx();
        let admitted = cx.view().port_admit(id, false, &w.assoc[1]);
        let got = admitted
            && ipc::port_poll_one_in(&mut cx, &w.table, h, &mut w.jobs, true)
                .unwrap()
                .is_some();
        cx.view().port_finish(id, &w.assoc[1], false, admitted, got);
        got
    };
    assert!(take(&mut w), "the first worker takes a packet");
    let rec = w.recs[2];
    assert!(w
        .reg
        .cx()
        .view()
        .port_waiter_register(rec, id, Via::NONE, || 1)
        .unwrap());
    w.commit();
    assert!(w.woken.is_empty(), "the second is woken past the limit");
    for n in 1..5 {
        w.reg.cx().view().port_leave(&w.assoc[1]);
        w.commit();
        assert!(
            w.woken.is_empty(),
            "the leave before take {n} woke the other worker"
        );
        assert!(take(&mut w), "the returning worker is refused at take {n}");
        w.commit();
        assert!(w.woken.is_empty(), "take {n} woke the other worker");
    }
}

impl World {
    /// Thread `t` files itself at the port `id`, through handle `h` of the model's table.
    fn file(&mut self, t: usize, h: Handle, id: ObjId) {
        let via = Via {
            table: kcore::hview::Lookup::id(&self.table),
            handle: h.0,
        };
        let rec = self.recs[t];
        assert!(self
            .reg
            .cx()
            .view()
            .port_waiter_register(rec, id, via, || 1)
            .unwrap());
        self.commit();
    }

    fn post(&mut self, h: Handle) {
        ipc::port_queue_in(
            &mut self.reg.cx(),
            &self.table,
            h,
            1,
            [0; 32],
            &mut self.jobs,
        )
        .unwrap();
        self.commit();
    }

    /// Thread `t` asks, takes one item of port `id` and finishes.
    fn take_one(&mut self, t: usize, h: Handle, id: ObjId) {
        let mut cx = self.reg.cx();
        assert!(cx.view().port_admit(id, false, &self.assoc[t]), "admitted");
        assert!(
            ipc::port_poll_one_in(&mut cx, &self.table, h, &mut self.jobs, true)
                .unwrap()
                .is_some()
        );
        cx.view().port_finish(id, &self.assoc[t], false, true, true);
        self.commit();
    }

    fn running(&self, id: ObjId) -> u32 {
        self.reg.reg.port_running(id).unwrap()
    }
}

/// A port destroyed with a thread still associated with it and another filed: the filed one is woken with no grant, and the association of the
/// first changes nothing of whatever port is made next.
#[test]
fn a_dead_ports_association_changes_nothing() {
    let mut w = World::new(1);
    let (h, id) = w.ports[1];
    w.post(h);
    w.take_one(1, h, id);
    w.file(2, h, id);
    w.table.close(&mut w.reg.cx(), h).unwrap();
    w.commit();
    assert_eq!(w.woken, [2], "the filed waiter is woken by the close");
    w.woken.clear();
    let rec = w.recs[2];
    assert!(
        !w.reg.cx().view().port_waiter_leave(rec, &w.assoc[2]),
        "a grant of a dead port"
    );
    assert_eq!(w.reg.reg.port_running(id), None);

    let mut q = ipc::Quota::new(&mut w.jobs, Payer::unpoliced(w.job));
    let h2 = ipc::port_create_limit_in(&mut w.reg.cx(), &mut w.table, &mut q, 1).unwrap();
    let id2 = w.table.get(h2).unwrap().obj;
    let slot = |id: ObjId| format!("{id:?}").split(", gen").next().unwrap().to_owned();
    assert_eq!(slot(id2), slot(id), "the slot is used again");
    w.post(h2);
    w.take_one(3, h2, id2);
    // (the stale association's block, wake, leave and exit)
    w.hooks.blocked(0, &w.assoc[1]);
    w.drain();
    assert_eq!(w.running(id2), 1, "after the block");
    w.hooks.woken(&w.assoc[1]);
    assert_eq!(w.running(id2), 1, "after the wake");
    w.reg.cx().view().port_leave(&w.assoc[1]);
    w.hooks.exited(0, &w.assoc[1]);
    w.commit();
    assert_eq!(w.running(id2), 1, "after the leave and the exit");
    w.reg.reg.obs_audit().unwrap();
}

/// A handle closed with a waiter filed through it: the waiter comes off, holds no grant, and a later packet wakes the one that is left.
#[test]
fn a_closed_handle_takes_its_waiter_off() {
    let mut w = World::new(1);
    let (h, id) = w.ports[1];
    let dup = w
        .table
        .duplicate(&mut w.reg.cx(), h, abi::rights::Rights::WAIT)
        .unwrap();
    w.file(1, h, id);
    w.file(2, dup, id);
    w.table.close(&mut w.reg.cx(), dup).unwrap();
    w.commit();
    assert_eq!(w.woken, [2], "the waiter of the closed handle");
    w.woken.clear();
    let rec = w.recs[2];
    assert!(
        !w.reg.cx().view().port_waiter_leave(rec, &w.assoc[2]),
        "a grant for a close"
    );
    assert_eq!(w.running(id), 0);
    w.post(h);
    assert_eq!(w.woken, [1], "the packet goes to the waiter that is left");
    w.reg.reg.obs_audit().unwrap();
}

/// A poll under a limit whose copy fails: the packet goes back, the unit goes back, and the waiter the limit held off is woken for it.
#[test]
fn a_failed_copy_gives_its_unit_to_a_waiter() {
    let mut w = World::new(1);
    let (h, id) = w.ports[1];
    w.post(h);
    assert!(w.reg.cx().view().port_admit(id, false, &w.assoc[1]));
    w.file(2, h, id);
    assert!(w.woken.is_empty(), "woken past the limit");
    let mut out = Vec::new();
    let r = ipc::port_poll_with(
        &mut w.reg.cx(),
        &w.table,
        h,
        (1, true),
        &mut out,
        &mut w.jobs,
        |_, _| Err(abi::status::Status::InvalidArgs),
        |r| r,
    );
    assert!(r.is_err(), "the copy failed");
    w.reg
        .cx()
        .view()
        .port_finish(id, &w.assoc[1], false, true, false);
    w.commit();
    assert_eq!(w.woken, [2]);
    assert_eq!(w.running(id), 1, "the woken waiter's unit alone");
}

/// A woken waiter that blocks before it polls (the wait for memory, a pager's page) holds no running unit and claims no item: with a limit of one, the
/// next waiter is woken for the one packet, and may take it; the blocked one is counted again as it wakes, and its take ends with nothing.
#[test]
fn a_woken_waiter_that_blocks_gives_its_unit_up() {
    let mut w = World::new(1);
    let (h, id) = w.ports[1];
    w.file(1, h, id);
    w.file(2, h, id);
    w.post(h);
    assert_eq!(w.woken, [2], "the most recent");
    w.woken.clear();
    let rec = w.recs[2];
    assert!(w.reg.cx().view().port_waiter_leave(rec, &w.assoc[2]));
    assert_eq!(w.running(id), 1, "the woken waiter's unit");
    w.hooks.blocked(0, &w.assoc[2]);
    w.drain();
    assert_eq!(w.woken, [1], "the port wakes another");
    w.woken.clear();
    let rec = w.recs[1];
    assert!(w.reg.cx().view().port_waiter_leave(rec, &w.assoc[1]));
    assert!(w.reg.cx().view().port_admit(id, true, &w.assoc[1]));
    let mut cx = w.reg.cx();
    assert!(
        ipc::port_poll_one_in(&mut cx, &w.table, h, &mut w.jobs, true)
            .unwrap()
            .is_some()
    );
    cx.view().port_finish(id, &w.assoc[1], true, true, true);
    w.commit();
    w.hooks.woken(&w.assoc[2]);
    assert_eq!(
        w.running(id),
        2,
        "a blocked thread that wakes is counted again"
    );
    assert!(w.reg.cx().view().port_admit(id, true, &w.assoc[2]));
    w.reg
        .cx()
        .view()
        .port_finish(id, &w.assoc[2], true, true, false);
    w.commit();
    assert_eq!(w.running(id), 1);
    assert!(w.woken.is_empty());
}

/// A thread admitted to a take that blocks in it (a fault in the copy) gives the unit up the same way, and the port serves the next item.
#[test]
fn a_take_that_blocks_holds_no_unit() {
    let mut w = World::new(1);
    let (h, id) = w.ports[1];
    w.post(h);
    w.post(h);
    assert!(w.reg.cx().view().port_admit(id, false, &w.assoc[1]));
    w.file(2, h, id);
    assert!(w.woken.is_empty(), "woken past the limit");
    w.hooks.blocked(0, &w.assoc[1]);
    w.drain();
    assert_eq!(w.woken, [2]);
    assert_eq!(w.running(id), 1, "the woken waiter's alone");
}

/// The same for a thread that exits in its take.
#[test]
fn a_thread_that_exits_in_its_take_gives_the_unit_back() {
    let mut w = World::new(1);
    let (h, id) = w.ports[1];
    w.post(h);
    assert!(w.reg.cx().view().port_admit(id, false, &w.assoc[1]));
    w.file(2, h, id);
    w.hooks.exited(0, &w.assoc[1]);
    w.drain();
    assert_eq!(w.woken, [2]);
    assert_eq!(w.running(id), 1);
}

/// A port with no limit: a waiter woken for an item that blocks before it takes has another waiter woken for it (one item, one waiter left idle:
/// the port wakes min(ready items, waiters) of the threads that can run); a thread that holds nothing marks no port when it blocks.
#[test]
fn a_claimant_on_a_port_with_no_limit_that_blocks_has_another_woken() {
    let mut w = World::new(1);
    let (h, id) = w.ports[0];
    w.file(1, h, id);
    w.file(2, h, id);
    // (a thread with no claim: nothing is marked)
    w.hooks.blocked(0, &w.assoc[3]);
    w.hooks.blocked(0, &w.assoc[1]);
    assert!(
        !w.hooks.has_marked(0),
        "a block with no claim marked a port"
    );
    w.post(h);
    assert_eq!(w.woken, [2], "one item, one waiter");
    w.woken.clear();
    let rec = w.recs[2];
    assert!(w.reg.cx().view().port_waiter_leave(rec, &w.assoc[2]));
    assert!(w.woken.is_empty(), "the leave woke a second waiter");
    w.hooks.blocked(0, &w.assoc[2]);
    w.drain();
    assert_eq!(w.woken, [1], "the item's other waiter");
    w.woken.clear();
    let rec = w.recs[1];
    assert!(w.reg.cx().view().port_waiter_leave(rec, &w.assoc[1]));
    assert!(w.reg.cx().view().port_admit(id, true, &w.assoc[1]));
    let mut cx = w.reg.cx();
    assert!(
        ipc::port_poll_one_in(&mut cx, &w.table, h, &mut w.jobs, true)
            .unwrap()
            .is_some()
    );
    cx.view().port_finish(id, &w.assoc[1], true, true, true);
    w.commit();
    // (the first claimant runs again, finds nothing, and its take ends)
    w.hooks.woken(&w.assoc[2]);
    assert!(w.reg.cx().view().port_admit(id, true, &w.assoc[2]));
    w.reg
        .cx()
        .view()
        .port_finish(id, &w.assoc[2], true, true, false);
    w.commit();
    // (its take over, it holds nothing: a block marks nothing)
    w.hooks.blocked(0, &w.assoc[2]);
    assert!(!w.hooks.has_marked(0));
    assert_eq!(w.running(id), 0);
    assert!(w.woken.is_empty());
}
