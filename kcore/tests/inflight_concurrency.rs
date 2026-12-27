//! The in-flight collector's barrier under the checkers (OSP6, OD324; INVARIANTS SW1 and IF1): a pass (`kcore::collect::Pass`, stepped a unit at a
//! time over the registry's shared part alone, with no registry lock and no owner, as KSC6's thread steps it, ORG3) runs while a reader takes handles out of queues and a writer puts one into a queue, on
//! the hot paths (`ipc::hot`, no registry lock).
//!
//! The graph: the reader's table holds `qb`; `cb` waits in `qb`'s queue and `xa` in `cb`'s, with no other holder. Both are all in flight: candidates.
//! `cb` is a root of the pass (its reference from `qb`'s queue is not a candidate's) and `xa` is reached only by following `cb`. The reader reads `cb`
//! out of `qb`, then `xa` out of `cb`; if the pass follows `cb` after the second read, only the take-out's barrier (the count first, then the shade)
//! keeps `xa`. Meanwhile the writer moves an event out of its table into a queue its own table names (the count first, then the shade: an object
//! that turns all in flight during the gather is either seen with its count or made live).
//!
//! After every interleaving, with the pass finished and its owed references paid: nothing a table names is freed, and every live object's in-flight
//! count is the number of queued entries that name it.
//!
//! OQ2 (INVARIANTS IF1, SW1): the same graph through **socket rights**: `qb`'s ring holds `cb` (an end of a pair made with RIGHTS) and `cb`'s ring holds an event; the reader
//! takes `cb` out of `qb`'s ring (a read with RIGHTS: the record leaves the ring in the commit, the count lowered and then the object shaded) and then the event out of `cb`'s, while the
//! pass runs over the shared part alone, and a writer sends an event of its own through a ring (the count raised, then the shade). `fault-socket-rights-no-shade` (the take-out does not
//! shade) must be caught by it.
//!
//! Negative control: `fault-copy-no-barrier` (the take-out, and a table's insert, do not shade what they move): some interleaving frees an object the
//! reader holds, and the test fails (`scripts/neg_control.sh`).
//!
//!   RUSTFLAGS="--cfg loom"    cargo test -p kcore --release --test inflight_concurrency
//!   RUSTFLAGS="--cfg shuttle" cargo test -p kcore --release --test inflight_concurrency
//!   RUSTFLAGS="--cfg shuttle" cargo test -p kcore --release --features fault-copy-no-barrier --test inflight_concurrency
#![cfg(any(loom, shuttle))]

use abi::Handle;
use kcore::collect::Pass;
use kcore::dying::Dying;
use kcore::handle::HandleTable;
use kcore::ipc::{channel_create, channel_write_from, event_create, hot};
use kcore::job::Jobs;
use kcore::object::{Cx, ObjId, Reach, Shared, SweepStep};
use kcore::observe::{Answer, View};
use kcore::sync::{AtomicBool, Ordering};
use kcore::timer::TimerSet;
use std::collections::BTreeMap;
use std::sync::Arc;

#[cfg(loom)]
use loom::{sync::Mutex, thread};
#[cfg(shuttle)]
use shuttle::{sync::Mutex, thread};

fn read_one(shared: &Shared<kcore::ipc::KObj>, table: &mut HandleTable, ch: Handle) -> Handle {
    let timers = TimerSet::new();
    let mut jobs = Jobs::new();
    let mut ans = Answer::new();
    ans.fit(shared).unwrap();
    let mut view = View::new(shared, &timers, &mut ans);
    let got = hot::channel_read(
        &mut view,
        table,
        ch,
        None,
        (64, 4),
        &mut jobs,
        (|_: &[u8]| Ok(()), |_: &[Handle]| Ok(())),
        &mut |_| {},
    )
    .unwrap();
    got.handles[0]
}

/// The objects every queue names, with their entries.
fn queued(reg: &kcore::object::Registry<kcore::ipc::KObj>) -> BTreeMap<ObjId, u32> {
    let mut q: BTreeMap<ObjId, u32> = BTreeMap::new();
    for &id in reg.live_ids().iter() {
        reg.with_obj(id, |o| {
            use kcore::object::Object;
            o.held(&mut |r| *q.entry(r).or_default() += 1);
        });
    }
    q
}

fn model() {
    let mut reg = kcore::ipc::KOwned::new();
    reg.cx().obs_enable().unwrap();
    let mut jobs = Jobs::new();
    let mut setup = HandleTable::new(16);
    let (qa, qb) = channel_create(&mut reg.cx(), &mut setup).unwrap();
    let (ca, cb) = channel_create(&mut reg.cx(), &mut setup).unwrap();
    let (xa, xb) = channel_create(&mut reg.cx(), &mut setup).unwrap();
    channel_write_from(&mut reg.cx(), &mut setup, ca, b"", &[xa], &mut jobs, None).unwrap();
    channel_write_from(&mut reg.cx(), &mut setup, qa, b"", &[cb], &mut jobs, None).unwrap();
    setup.close(&mut reg.cx(), ca).unwrap();
    setup.close(&mut reg.cx(), xb).unwrap();
    // (the reader's table takes qb; the writer's has a pair and an event of its own)
    let mut rtable = HandleTable::new(16);
    let e = setup.remove_for_transfer(&mut reg, qb).unwrap();
    let qb = rtable.insert(&mut reg, e.obj, e.rights).unwrap();
    let mut wtable = HandleTable::new(16);
    let (wa, wb) = channel_create(&mut reg.cx(), &mut wtable).unwrap();
    // (the hot write below is not the first message of its end: that is the full path's, which makes the floor of the maps, KLIM15)
    kcore::ipc::channel_write(&mut reg.cx(), &mut wtable, wa, b"", &[]).unwrap();
    kcore::ipc::channel_read(&mut reg.cx(), &mut wtable, wb, 8, 0).unwrap();
    let ev = event_create(&mut reg.cx(), &mut wtable).unwrap();
    let shared = reg.shared().clone();
    let reg = Arc::new(Mutex::new(reg));
    // (the reader starts its reads when the pass has its roots: the window the barrier is for; without the gate the reads are almost always over
    // before the gather is)
    let rooted = Arc::new(AtomicBool::new(false));
    // (and the pass follows `cb` once the reader has it: what is left to race is the take-out of `xa` against the flood's look at `cb`'s queue)
    let first = Arc::new(AtomicBool::new(false));

    let collector = {
        let shared = shared.clone();
        let rooted = rooted.clone();
        let first = first.clone();
        thread::spawn(move || {
            // (ORG3: the pass runs over the registry's shared part alone, as the kernel's collector does: its own timers, dying list and answer, no registry
            // lock and no owner; the reader and the writer run beside it with theirs)
            let timers = TimerSet::new();
            let reach = Reach {
                shared: &shared,
                timers: &timers,
                ledger: None,
                bracket: None,
            };
            let mut dying = Dying::new();
            let mut ans = Answer::new();
            ans.fit(&shared).unwrap();
            let mut cx = Cx {
                reach: &reach,
                dying: &mut dying,
                ans: &mut ans,
            };
            let mut pass = Pass::new();
            assert!(pass.begin(&mut cx));
            let mut n = 0;
            loop {
                let done = matches!(pass.step(&mut cx, 1), SweepStep::Done(_));
                if done || pass.flooding() {
                    rooted.store(true, Ordering::SeqCst);
                }
                if pass.flooding() {
                    while !first.load(Ordering::SeqCst) {
                        thread::yield_now();
                    }
                }
                if done {
                    break;
                }
                n += 1;
                assert!(n < 200, "a pass does not end");
                thread::yield_now();
            }
            // (what its freeing left owed, paid by the thread that ran it)
            let mut m = 0;
            while !cx.release_step(kcore::object::RELEASE_UNITS) {
                m += 1;
                assert!(m < 1000);
            }
        })
    };
    let reader = {
        let shared = shared.clone();
        let first = first.clone();
        thread::spawn(move || {
            while !rooted.load(Ordering::SeqCst) {
                thread::yield_now();
            }
            let cb = read_one(&shared, &mut rtable, qb);
            first.store(true, Ordering::SeqCst);
            let _xa = read_one(&shared, &mut rtable, cb);
            rtable
        })
    };
    let writer = {
        let shared = shared.clone();
        thread::spawn(move || {
            let timers = TimerSet::new();
            let mut jobs = Jobs::new();
            let mut ans = Answer::new();
            ans.fit(&shared).unwrap();
            let mut view = View::new(&shared, &timers, &mut ans);
            hot::channel_write(&mut view, &mut wtable, wa, b"e".to_vec(), &[ev], &mut jobs)
                .unwrap();
            wtable
        })
    };
    collector.join().unwrap();
    let rtable = reader.join().unwrap();
    let wtable = writer.join().unwrap();
    let mut reg = reg.lock().unwrap();
    let mut n = 0;
    while !reg.release_step(kcore::object::RELEASE_UNITS) {
        n += 1;
        assert!(n < 1000);
    }
    for t in [&setup, &rtable, &wtable] {
        for o in t.objects() {
            assert!(
                reg.is_alive(o),
                "SW1: a pass freed {o:?}, which a table names"
            );
        }
    }
    let q = queued(&reg);
    let shared = reg.shared();
    for &id in reg.live_ids().iter() {
        assert_eq!(
            shared.infl(id),
            q.get(&id).copied().unwrap_or(0),
            "IF1: the in-flight count of {id:?} is not its queued entries"
        );
    }
    drop(reg);
    let _ = (rtable, wtable, setup);
}

/// T346 (OD160): schedules known to show a planted fault, run before the random search so that the fault's negative control is caught on every run,
/// not on most (a random search alone missed `fault-cpu-alarm-no-retry` and `fault-takeout-no-shade` about one run in thirty). Each seed is one
/// schedule of shuttle's random scheduler: the one it prints as "failing seed" when a run catches the fault, replayed with
/// `check_random_with_seed(.., seed, 1)`. Without the fault they are a few more schedules of the search. A seed names a schedule of this model over
/// this code: when a change moves the schedules and a control is no longer caught (`scripts/neg_control.sh` says so), run the control's command
/// with the fault, take the new "failing seed" lines from its output and put them here.
#[cfg(shuttle)]
fn known_schedules(f: impl Fn() + Send + Sync + 'static, seeds: &[u64]) {
    let f = std::sync::Arc::new(f);
    for &seed in seeds {
        let f = f.clone();
        shuttle::check_random_with_seed(move || f(), seed, 1);
    }
}

fn explore(f: impl Fn() + Send + Sync + 'static) {
    #[cfg(loom)]
    {
        let mut b = loom::model::Builder::new();
        b.preemption_bound = Some(2);
        // (ORG2: a call's slots and koids come as tickets with the admission and the observers' record arena starts with 64 records, so a schedule has more atomic steps than
        // loom's default 1,000 branches: the model is the same, its schedules longer)
        b.max_branches = 10_000;
        b.check(f);
    }
    #[cfg(shuttle)]
    {
        // (random schedules, and PCT, which puts one thread ahead of another for long runs: the take-out before the flood's look is such a run)
        let f = Arc::new(f);
        let g = f.clone();
        let h = f.clone();
        // (`fault-copy-no-barrier`, then `fault-takeout-no-shade`)
        known_schedules(
            move || h(),
            &[
                10772752911454768784,
                11102492361636621194,
                10407082793478373859,
                13253303149411875409,
                // (ORG2 moved the schedules again: `fault-takeout-no-shade`'s failing seeds over the tickets)
                11447860988153188010,
                17435449998814111017,
                5700340170579905917,
                625873269971715154,
                // (IPF2: a slot's port words moved the schedules again: more of `fault-takeout-no-shade`'s)
                5910708684916241967,
                9805228974619065136,
                10019285440807187592,
                11415700541997776837,
                // (KLIM15 and KLIM12 moved them again: ten of `fault-takeout-no-shade`'s, found by replaying 400,000 seeds one schedule each, about one in 40,000)
                14902425304463155735,
                11846052149685698670,
                9641092201112417271,
                1549714582792519959,
                2631795930649901115,
                1417987692868563413,
                13167108878725359472,
                712328166026054835,
                11697171012290933150,
                512168387858662786,
                // (the io-vmo-async epic moved them again: twelve more, found by replaying 6,000,000 seeds one schedule each, about one in 28,000)
                16468336021570250948,
                11598806924761732308,
                5923857326907208484,
                12690582525878027289,
                13178875937483309218,
                4157521255489694494,
                7238078324787066891,
                11493683857966494936,
                16920811609412054967,
                6011482741176662150,
                8472840580547401962,
                16862335659055208490,
            ],
        );
        // (the no-retry epic moved the schedules once more: 3,200,000 single random schedules, one for each of the seeds 1..400,000 from eight starting points, showed
        // `fault-takeout-no-shade` in none, where one in 28,000 had before. A PCT run of known seed and depth 6 does, on every one of the first seeds: seeds 1 to 4 here, each 2000 schedules)
        for seed in 1..=4u64 {
            let h = f.clone();
            shuttle::Runner::new(
                shuttle::scheduler::PctScheduler::new_from_seed(seed, 6, 2000),
                Default::default(),
            )
            .run(move || h());
        }
        shuttle::check_random(move || f(), 1000);
        shuttle::check_pct(move || g(), 2000, 3);
    }
}

#[test]
fn a_pass_beside_reads_and_writes_frees_nothing_held() {
    explore(model);
}

/// A read with RIGHTS of `ch` in `table` (under the registry's lock: the pass beside it does not take it), the handle it took.
fn read_rights(reg: &Mutex<kcore::ipc::KOwned>, table: &mut HandleTable, ch: Handle) -> Handle {
    let mut g = reg.lock().unwrap();
    let (_, h) = kcore::ipc::socket_read_rights(&mut g.cx(), table, ch, 8).unwrap();
    h.expect("the read took the record")
}

/// A read with RIGHTS as the kernel makes it, in its steps (**shuttle only**, OQ2/SW1): the claim and the commit, which takes the record out of the ring (the count lowered, then the
/// object shaded: the barrier `fault-socket-rights-no-shade` removes), under the registry's lock; then the lock is let go, `taken` is raised, the read waits for the pass to end (the
/// order that matters is forced: shuttle's schedules are random, and without it the pass is almost never over a record's object in the window); then the handle is inserted
/// in a second take of the lock, which shades as well. With the take-out's shade gone, a pass that gathered the object and finds no ring holding it frees it before the insert.
#[cfg(shuttle)]
fn read_rights_steps(
    reg: &Mutex<kcore::ipc::KOwned>,
    table: &mut HandleTable,
    ch: Handle,
    (taken, ended): (&AtomicBool, &AtomicBool),
) -> Handle {
    let e = {
        let mut g = reg.lock().unwrap();
        table.reserve(1).unwrap();
        let mut claim =
            kcore::ipc::socket_claim_rights(&mut g.cx(), &*table, ch, 8, Some(true)).unwrap();
        kcore::ipc::socket_commit_rights(&mut g.cx(), &mut claim, &mut Jobs::new())
            .unwrap()
            .expect("the read took the record")
    };
    taken.store(true, Ordering::SeqCst);
    while !ended.load(Ordering::SeqCst) {
        thread::yield_now();
    }
    let mut g = reg.lock().unwrap();
    table.insert(&mut g.cx(), e.obj, e.rights).unwrap()
}

/// The peeker's setup (OQ2 review, SW1; **shuttle only**: the loom run of this model takes 107 s without it and 260 s with it, in a job once cancelled at its 10 minutes; the
/// deterministic `peek_dup_barrier` and the shuttle run, with control `fault-socket-dup-plain-retain`, hold the case): `sb` is held by its own ring alone, through a duplicate of its
/// handle, once the one who read it out of `pb` has closed its handle: garbage a pass gathers. Returns the entry the peeker copied out of `pb`'s ring before that read.
#[cfg(shuttle)]
fn peek_setup(reg: &mut kcore::ipc::KOwned, setup: &mut HandleTable) -> kcore::handle::Entry {
    use kcore::ipc::{socket_create_rights, socket_write_rights};
    let (pa, pb) = socket_create_rights(&mut reg.cx(), setup).unwrap();
    let (sa, sb) = socket_create_rights(&mut reg.cx(), setup).unwrap();
    let sb2 = setup
        .duplicate(&mut reg.cx(), sb, abi::rights::Rights::SAME)
        .unwrap();
    socket_write_rights(&mut reg.cx(), setup, sa, sb2, b"y").unwrap();
    socket_write_rights(&mut reg.cx(), setup, pa, sb, b"z").unwrap();
    setup.close(&mut reg.cx(), sa).unwrap();
    let entry = {
        let mut buf = [0u8; 8];
        kcore::ipc::socket_peek_rights(
            &mut reg.cx(),
            setup,
            pb,
            8,
            &mut buf,
            &mut |_: &[u8]| Ok(()),
        )
        .unwrap()
        .1
        .expect("the peek shows the record")
    };
    {
        let (_, h) = kcore::ipc::socket_read_rights(&mut reg.cx(), setup, pb, 8).unwrap();
        setup.close(&mut reg.cx(), h.unwrap()).unwrap();
    }
    entry
}

/// The steps of a peek's duplicate (`socket_dup_entry`) after the entry was copied out of the ring, the lock let go between the reference and the insert: the pass may end between
/// them, as it may in the kernel, where no one lock covers both. It waits for the pass to flood first, and the pass waits for it (the order that matters is forced: shuttle's schedules are random). Shuttle only (loom runs this model without a peeker).
#[cfg(shuttle)]
fn peek_steps(
    reg: &Mutex<kcore::ipc::KOwned>,
    mut ptable: HandleTable,
    e: kcore::handle::Entry,
    (rooted, peeked, ended): (&AtomicBool, &AtomicBool, &AtomicBool),
) -> HandleTable {
    while !rooted.load(Ordering::SeqCst) {
        thread::yield_now();
    }
    let took = {
        let mut g = reg.lock().unwrap();
        ptable.reserve(1).unwrap();
        kcore::ipc::socket_dup_take(&mut g.cx(), e.obj)
    };
    peeked.store(true, Ordering::SeqCst);
    // (the lock is let go: another thread's steps may come between the two takes of it; here the whole pass does, as the other reader's insert waits for it too)
    if took {
        while !ended.load(Ordering::SeqCst) {
            thread::yield_now();
        }
        let mut g = reg.lock().unwrap();
        ptable.insert(&mut g.cx(), e.obj, e.rights).unwrap();
    }
    ptable
}

fn socket_model() {
    use kcore::ipc::{socket_create_rights, socket_write_rights};
    let mut reg = kcore::ipc::KOwned::new();
    reg.cx().obs_enable().unwrap();
    let mut setup = HandleTable::new(16);
    let (qa, qb) = socket_create_rights(&mut reg.cx(), &mut setup).unwrap();
    let (ca, cb) = socket_create_rights(&mut reg.cx(), &mut setup).unwrap();
    let xa = event_create(&mut reg.cx(), &mut setup).unwrap();
    socket_write_rights(&mut reg.cx(), &mut setup, ca, xa, b"x").unwrap();
    socket_write_rights(&mut reg.cx(), &mut setup, qa, cb, b"c").unwrap();
    setup.close(&mut reg.cx(), ca).unwrap();
    let mut rtable = HandleTable::new(16);
    let e = setup.remove_for_transfer(&mut reg, qb).unwrap();
    let qb = rtable.insert(&mut reg, e.obj, e.rights).unwrap();
    #[cfg(shuttle)]
    let peeked_entry = peek_setup(&mut reg, &mut setup);
    #[cfg(shuttle)]
    let ptable = HandleTable::new(16);
    let mut wtable = HandleTable::new(16);
    let (wa, _wb) = socket_create_rights(&mut reg.cx(), &mut wtable).unwrap();
    let ev = event_create(&mut reg.cx(), &mut wtable).unwrap();
    let shared = reg.shared().clone();
    let reg = Arc::new(Mutex::new(reg));
    let rooted = Arc::new(AtomicBool::new(false));
    let first = Arc::new(AtomicBool::new(false));
    // (the peeker takes its reference once the pass floods and the pass waits for it: shuttle's schedules are random, so the order that matters is forced; the loom run has no peeker)
    #[cfg(shuttle)]
    let peeked = Arc::new(AtomicBool::new(false));
    // (the reader's second read has taken its record out and waits for the pass to end before it inserts the handle; shuttle only)
    #[cfg(shuttle)]
    let (taken, ended) = (
        Arc::new(AtomicBool::new(false)),
        Arc::new(AtomicBool::new(false)),
    );

    let collector = {
        let shared = shared.clone();
        let rooted = rooted.clone();
        let first = first.clone();
        #[cfg_attr(loom, allow(unused_variables))]
        #[cfg(shuttle)]
        let peeked = peeked.clone();
        #[cfg(shuttle)]
        let (taken, ended) = (taken.clone(), ended.clone());
        thread::spawn(move || {
            let timers = TimerSet::new();
            let reach = Reach {
                shared: &shared,
                timers: &timers,
                ledger: None,
                bracket: None,
            };
            let mut dying = Dying::new();
            let mut ans = Answer::new();
            ans.fit(&shared).unwrap();
            let mut cx = Cx {
                reach: &reach,
                dying: &mut dying,
                ans: &mut ans,
            };
            let mut pass = Pass::new();
            assert!(pass.begin(&mut cx));
            let mut n = 0;
            loop {
                let done = matches!(pass.step(&mut cx, 1), SweepStep::Done(_));
                if done || pass.flooding() {
                    rooted.store(true, Ordering::SeqCst);
                }
                if pass.flooding() {
                    #[cfg(shuttle)]
                    while !(first.load(Ordering::SeqCst)
                        && peeked.load(Ordering::SeqCst)
                        && taken.load(Ordering::SeqCst))
                    {
                        thread::yield_now();
                    }
                    #[cfg(loom)]
                    while !first.load(Ordering::SeqCst) {
                        thread::yield_now();
                    }
                }
                if done {
                    break;
                }
                n += 1;
                assert!(n < 200, "a pass does not end");
                thread::yield_now();
            }
            #[cfg(shuttle)]
            ended.store(true, Ordering::SeqCst);
            let mut m = 0;
            while !cx.release_step(kcore::object::RELEASE_UNITS) {
                m += 1;
                assert!(m < 1000);
            }
        })
    };
    #[cfg(shuttle)]
    let rooted_p = rooted.clone();
    let reader = {
        let reg = reg.clone();
        let first = first.clone();
        #[cfg(shuttle)]
        let (taken, ended) = (taken.clone(), ended.clone());
        thread::spawn(move || {
            while !rooted.load(Ordering::SeqCst) {
                thread::yield_now();
            }
            let cb = read_rights(&reg, &mut rtable, qb);
            first.store(true, Ordering::SeqCst);
            #[cfg(shuttle)]
            let _xa = read_rights_steps(&reg, &mut rtable, cb, (&taken, &ended));
            #[cfg(loom)]
            let _xa = read_rights(&reg, &mut rtable, cb);
            rtable
        })
    };
    // (OQ2 review: a peek with RIGHTS is two steps with no lock between them, as the call is: the entry copied out of the ring, then the duplicate)
    let writer = {
        let reg = reg.clone();
        thread::spawn(move || {
            let mut g = reg.lock().unwrap();
            socket_write_rights(&mut g.cx(), &mut wtable, wa, ev, b"e").unwrap();
            drop(g);
            wtable
        })
    };
    // (the peeker, under shuttle only: the test's own thread, beside the collector, the reader and the writer)
    #[cfg(shuttle)]
    let ptable = peek_steps(&reg, ptable, peeked_entry, (&rooted_p, &peeked, &ended));
    collector.join().unwrap();
    let rtable = reader.join().unwrap();
    let wtable = writer.join().unwrap();
    let mut reg = reg.lock().unwrap();
    let mut n = 0;
    while !reg.release_step(kcore::object::RELEASE_UNITS) {
        n += 1;
        assert!(n < 1000);
    }
    #[cfg(shuttle)]
    let tables = [&setup, &rtable, &wtable, &ptable];
    #[cfg(loom)]
    let tables = [&setup, &rtable, &wtable];
    for t in tables {
        for o in t.objects() {
            assert!(
                reg.is_alive(o),
                "SW1: a pass freed {o:?}, which a table names"
            );
        }
    }
    let q = queued(&reg);
    let shared = reg.shared();
    for &id in reg.live_ids().iter() {
        assert_eq!(
            shared.infl(id),
            q.get(&id).copied().unwrap_or(0),
            "IF1: the in-flight count of {id:?} is not its queued entries"
        );
    }
    drop(reg);
    let _ = (rtable, wtable, setup);
}

/// OQ2: the same pass beside reads of socket rights and a write of one (`fault-socket-rights-no-shade` must be caught by it).
#[test]
fn a_pass_beside_socket_rights_frees_nothing_held() {
    explore(socket_model);
}
