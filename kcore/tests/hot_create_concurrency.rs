//! OSP5: creation and the last close with no `OBJ0` on several harts (`kcore::ipc::hot`'s `channel_create`, `event_create` and `close`, over views
//! of one registry's shared part, each caller under its own table's lock, `HT`, and none under a registry-wide lock). Two threads make and close
//! channels and events in a loop while a third looks objects up by their published words and signals an event of its own. Every interleaving the
//! checker tries ends with: no slot and no koid handed to two live objects at once (each object made has an id and a koid no other has had), the
//! live count back where it started, and the job's ledger back to zero (each creation's charge credited exactly once by its close); the observer
//! lists are whole (`obs_audit`).
//!
//! Negative control (a mutation made by hand once, OSP5: a hot destruction that gives its slot back twice, or a creation's room that gives back a slot
//! it used) is caught by the duplicate-id check; see the report of the change.
//!
//! Three more models (review of OSP5, findings 1 and 4):
//! * `payer_model`: a hot `channel_create(hJ)` races the close of `hJ`, the job's last handle (its object destroyed on the full path and its use of
//!   the job let go), and a `job_create` that may reuse the freed record's slot: the creation is charged to the job `hJ` named, or answers
//!   BAD_HANDLE, or goes to the full path, and never charges the new job. Negative control `fault-hot-payer-unheld` (the payer resolved with no
//!   use of the job kept) must fail it.
//! * `admission_model` (ORG2): two hot makers beside two full-path creators **with no lock of the registry's** (`reserve_for` takes slot tickets,
//!   `create_charged` places in them, with a moment between; `promise` then `create_promised`), the cap a few objects above the setup's: after every step
//!   the admitted objects (live and promised) are within the cap, no koid is handed out twice, no slot is in two tickets or holds two objects, and every
//!   admission a refused or finished call took is given back. Negative control `fault-stash-shared` (the old stash: the slot of the last `reserve_for`,
//!   whoever's, is where the next creation places) must fail it.
//! * `sweep_model`: hot creations racing a sweep's start (the roots shaded under the table's lock, which stands in for `HT` and for the kernel's
//!   wait for every epoch section before the roots are read): nothing a hot creation made and inserted is freed (SW1: the born mark or the
//!   root's shade). No negative control of its own: the two protections (the born mark of `Shared::place` and the shade of a new handle,
//!   `fault-insert-no-shade`) each cover the other's interleavings here, so neither alone can be seen failing.
//!
//!   RUSTFLAGS="--cfg shuttle" cargo test -p kcore --release --test hot_create_concurrency --target-dir target/shuttle
#![cfg(shuttle)]

use abi::Handle;
use kcore::aspace::VmoRef;
use kcore::handle::HandleTable;
use kcore::ipc::hot::{self, CreateRoom};
use kcore::ipc::{event_create, KObj, Kobjs};
use kcore::job::{JobId, Jobs, JobsAt, Limits, Payer, Resource};
use kcore::object::{ObjId, Shared, SlotTickets};
use kcore::observe::{Answer, View};
use kcore::timer::TimerSet;
use shuttle::sync::Mutex;
use shuttle::thread;
use std::sync::Arc;

/// The job heads and the machine, each a share read before the threads start (LGS2: the ledger charges through the machine).
type Shares = (
    Arc<kcore::jobhead::JobHeads>,
    std::sync::Arc<kcore::machine::Machine>,
);

/// The ledger behind the checker's mutex: taken around each use (`JobsAt::with`), as the kernel's ledger gate is entered (LGS3). A destroyed
/// object's credit goes to the ledger the registry is bound to (`Registry::bind_ledger`) at once, with no mutex: the ledger's counters are atomics.
struct Ledger(
    Arc<Mutex<Jobs>>,
    Arc<kcore::jobhead::JobHeads>,
    std::sync::Arc<kcore::machine::Machine>,
);

impl Ledger {
    fn of(jobs: Arc<Mutex<Jobs>>) -> Ledger {
        let (heads, machine) = {
            let j = jobs.lock().unwrap();
            (j.heads_shared().clone(), j.machine_shared().clone())
        };
        Ledger(jobs, heads, machine)
    }
}

impl JobsAt for Ledger {
    #[allow(clippy::panic)] // INVARIANT: the hot calls reach the ledger only through `with`
    fn ledger(&mut self) -> &Jobs {
        panic!("the model's ledger is reached through `with`")
    }
    fn with(&mut self, f: &mut dyn FnMut(&Jobs)) {
        let g = self.0.lock().unwrap();
        f(&g);
    }
    fn heads(&self) -> &kcore::jobhead::JobHeads {
        &self.1
    }
    fn machine(&self) -> &kcore::machine::Machine {
        &self.2
    }
    fn processes(&self, id: JobId) -> u64 {
        self.0.lock().unwrap().processes(id)
    }
}

/// Rounds each maker makes (a channel and an event a round, all closed at its end).
const ROUNDS: usize = 2;

struct Made {
    ids: Vec<(ObjId, u64)>,
}

fn view<'a>(shared: &'a Shared<KObj>, timers: &'a TimerSet, ans: &'a mut Answer) -> View<'a, KObj> {
    ans.fit(shared).unwrap();
    View::new(shared, timers, ans)
}

/// One maker: `ROUNDS` rounds of a channel and an event made and closed, hot, in its own table; the ids and koids it saw.
fn maker(shared: Arc<Shared<KObj>>, jobs: Arc<Mutex<Jobs>>, (cp, ep): (Payer, Payer)) -> Made {
    let timers = TimerSet::new();
    let table = Mutex::new(HandleTable::new(64));
    let mut ledger = Ledger::of(jobs);
    let mut ans = Answer::new();
    let mut ids = Vec::new();
    for _ in 0..ROUNDS {
        let mut hs: Vec<Handle> = Vec::new();
        {
            let mut room = CreateRoom::channel(&shared).unwrap();
            let mut t = table.lock().unwrap();
            let mut v = view(&shared, &timers, &mut ans);
            let (a, b) = hot::channel_create(&mut v, &mut t, &mut room, cp, &mut ledger).unwrap();
            hs.extend([a, b]);
        }
        {
            let mut room = CreateRoom::one(&shared).unwrap();
            let mut t = table.lock().unwrap();
            let mut v = view(&shared, &timers, &mut ans);
            hs.push(hot::event_create(&mut v, &mut t, &mut room, ep, &mut ledger).unwrap());
        }
        for &h in &hs {
            let id = table.lock().unwrap().get(h).unwrap().obj;
            ids.push((id, shared.koid_of(id).unwrap()));
        }
        for h in hs {
            let closed = {
                let mut t = table.lock().unwrap();
                let mut v = view(&shared, &timers, &mut ans);
                {
                    let mut c = hot::Closed::default();
                    hot::close(&mut v, &mut t, h, &mut c).map(|()| c)
                }
                .unwrap()
            };
            assert!(closed.destroyed(), "the last handle's close destroys");
            assert!(ans.release().is_empty(), "nothing is the full path's");
            if let Some(c) = closed.credit {
                kcore::ipc::apply_credit(&mut ledger, c);
            }
        }
        ans.clear();
    }
    Made { ids }
}

/// The looker: every slot's published word read and the object looked at under its lock (a lookup's derived signals), and its own event signalled,
/// while the makers create and destroy around it.
fn looker(shared: Arc<Shared<KObj>>, table: HandleTable, ev: Handle) {
    let timers = TimerSet::new();
    let mut ans = Answer::new();
    for round in 0..2u32 {
        let n = shared.cells().len() as u32;
        for i in 0..n {
            if let Some(id) = shared
                .cells()
                .published(i)
                .and_then(|gen| ObjId::from_words([u64::from(i), gen]))
            {
                let v = view(&shared, &timers, &mut ans);
                // (a word is read only of a live object: one destroyed meanwhile answers nothing)
                let _ = v.derived_signals(id);
            }
        }
        let mut v = view(&shared, &timers, &mut ans);
        hot::object_signal(&mut v, &table, ev, 0, 1 << (24 + round)).unwrap();
        ans.clear();
    }
}

fn model() {
    let mut own_reg = kcore::ipc::KOwned::new();
    let mut reg = own_reg.cx();
    let jobs = Jobs::new();
    let job = jobs.create(JobId::ROOT, Limits::UNLIMITED).unwrap();
    let cp = jobs.admit(job, abi::deny::CHANNEL).unwrap();
    let ep = jobs.admit(job, abi::deny::EVENT).unwrap();
    // (LGS3: the registry's ledger, which a hot creation needs and a destruction credits at once)
    reg.bind_ledger_late(&jobs);
    let mut lt = HandleTable::new(8);
    let ev = event_create(&mut reg, &mut lt).unwrap();
    let base = reg.live();
    let shared = reg.shared().clone();
    let jobs = Arc::new(Mutex::new(jobs));
    let mut ts = Vec::new();
    for _ in 0..2 {
        let (s, j) = (shared.clone(), jobs.clone());
        ts.push(thread::spawn(move || maker(s, j, (cp, ep))));
    }
    let s = shared.clone();
    let look = thread::spawn(move || looker(s, lt, ev));
    let mut all: Vec<(ObjId, u64)> = Vec::new();
    for t in ts {
        all.extend(t.join().unwrap().ids);
    }
    look.join().unwrap();
    let made = all.len();
    let mut ids: Vec<ObjId> = all.iter().map(|&(id, _)| id).collect();
    ids.sort();
    ids.dedup();
    assert_eq!(
        ids.len(),
        made,
        "a slot was handed to two objects with one generation"
    );
    let mut koids: Vec<u64> = all.iter().map(|&(_, k)| k).collect();
    koids.sort_unstable();
    koids.dedup();
    assert_eq!(koids.len(), made, "a koid was handed out twice");
    assert_eq!(reg.live(), base, "the live count is back");
    let j = jobs.lock().unwrap();
    let u = j.usage(job).unwrap();
    assert_eq!(
        u.get(Resource::Objects),
        0,
        "every object's charge was credited once"
    );
    assert_eq!(u.get(Resource::KernelBytes), 0);
    drop(j);
    reg.obs_audit().unwrap();
}

#[test]
fn makers_and_a_looker_never_share_a_slot_or_a_koid_and_the_ledger_returns_to_zero() {
    shuttle::check_random(model, 3000);
}

// ---------------------------------------------------------------------------------------------------------------------------------------------
// The payer of a hot creation held across the call (review of OSP5, finding 1).

/// How the maker spends the window between resolving the payer and creating: `Raced`, it yields and the scheduler decides how far the closer gets;
/// `Ordered` (T356), the closer starts once the payer is held, and the maker goes on once the closer is done, so that every schedule has the whole close,
/// destruction and new job inside the window.
enum Window {
    Raced,
    Ordered {
        held: shuttle::sync::mpsc::Sender<()>,
        done: shuttle::sync::mpsc::Receiver<()>,
    },
}

/// A hot `channel_create(hJ)` as the kernel makes it (`user::hot::create_hot`): the payer resolved and held under the caller's `HT`
/// (`hot::payer_take`), the lock let go, the creation under `HT` again, the use given back (`hot::payer_give`). The job charged, or the call's
/// answer when the handle was gone (BAD_HANDLE); `None` when the creation went to the full path (`Full`: a credit owed by the close, nothing
/// changed).
fn hot_create_payer(
    shared: &Shared<KObj>,
    table: &Mutex<HandleTable>,
    jobs: &Arc<Mutex<Jobs>>,
    heads: &Shares,
    hj: Handle,
    window: Window,
) -> Result<Option<JobId>, abi::status::Status> {
    let timers = TimerSet::new();
    // (the heads passed in, not read under the ledger's lock: the model's schedule has no take the kernel's does not)
    let mut ledger = Ledger(jobs.clone(), heads.0.clone(), heads.1.clone());
    let payer = {
        let t = table.lock().unwrap();
        hot::payer_take(
            shared.cells(),
            &t,
            (JobId::ROOT, hj.0, abi::deny::CHANNEL),
            &mut ledger,
        )?
        .expect("the policy admits channels")
    };
    // (the window the review found: the handle may be closed and the job's slot reused here. The close, the job object's destruction (JBO1: its
    // head cleared, its parent's count down) and the new job are many scheduling points, so yields alone put the whole of them inside the window in
    // few schedules: `Window::Ordered` puts them there in every one)
    match window {
        Window::Raced => {
            for _ in 0..64 {
                thread::yield_now();
            }
        }
        Window::Ordered { held, done } => {
            held.send(()).unwrap();
            done.recv().unwrap();
        }
    }
    let made = {
        let mut room = CreateRoom::channel(shared).unwrap();
        let mut ans = Answer::new();
        let mut t = table.lock().unwrap();
        let mut v = view(shared, &timers, &mut ans);
        hot::channel_create(&mut v, &mut t, &mut room, payer, &mut ledger)
    };
    hot::payer_give(&mut ledger, payer);
    Ok(made.ok().map(|_| payer.job()))
}

/// The job handle's close (its last: the object destroyed on the full path, under the stand-in for `OBJ0`, and its use of the job let go as the
/// kernel's `bury` does), then a `job_create` that may reuse the freed record's slot. The new job.
fn close_job_and_make_another(
    reg: &Mutex<kcore::ipc::KOwned>,
    table: &Mutex<HandleTable>,
    jobs: &Arc<Mutex<Jobs>>,
    heads: &Shares,
    hj: Handle,
) -> JobId {
    let shared = reg.lock().unwrap().shared().clone();
    let timers = TimerSet::new();
    let mut ans = Answer::new();
    {
        let mut t = table.lock().unwrap();
        let mut v = view(&shared, &timers, &mut ans);
        let mut c = hot::Closed::default();
        hot::close(&mut v, &mut t, hj, &mut c).unwrap();
        assert!(!c.destroyed(), "a job object is the full path's to destroy");
    }
    {
        let mut r = reg.lock().unwrap();
        for &o in ans.release().iter() {
            r.cx().release(o);
        }
        for dead in r.cx().take_cleanups() {
            if let KObj::Job(j) = dead {
                assert!(
                    kcore::ipc::job_object_gone(
                    &mut r.cx(),
                    &mut Ledger(jobs.clone(), heads.0.clone(), heads.1.clone()),
                    &j,
                ).is_none(),
                    "no exception channel in this world (JBO2: the end would be the destroyer's to close)"
                );
            }
        }
    }
    // (KLIM1: a freed job's slot is used again only after the collector's unlink took it out of its parent's list: the collector's step is made here, as the
    // kernel's collector makes it after the close's call, so that the job made next can take the old job's slot, the reuse the control needs)
    let mut j = jobs.lock().unwrap();
    j.unlink_pending(usize::MAX);
    j.create(JobId::ROOT, Limits::UNLIMITED).unwrap()
}

fn payer_model(ordered: bool) {
    let mut reg = kcore::ipc::KOwned::new();
    let mut jobs = Jobs::new();
    let job = jobs.create(JobId::ROOT, Limits::UNLIMITED).unwrap();
    reg.reg.bind_ledger_late(&jobs);
    let mut t = HandleTable::new(16);
    // (the new job's object is a live child job object of the root: one in the root's `direct`, JBO1)
    kcore::ipc::job_direct_up(&mut reg.cx(), jobs.heads(), JobId::ROOT).unwrap();
    let hj = kcore::ipc::job_object_create(
        &mut reg.cx(),
        &mut t,
        job,
        abi::rights::Rights::JOB,
        &mut kcore::ipc::Quota::new(&mut jobs, Payer::unpoliced(JobId::ROOT)),
    )
    .unwrap();
    let shared = reg.shared().clone();
    let reg = Arc::new(Mutex::new(reg));
    let table = Arc::new(Mutex::new(t));
    let heads: Shares = (jobs.heads_shared().clone(), jobs.machine_shared().clone());
    let jobs = Arc::new(Mutex::new(jobs));
    let (window, turn) = if ordered {
        let (held, held_rx) = shuttle::sync::mpsc::channel();
        let (done_tx, done) = shuttle::sync::mpsc::channel();
        (Window::Ordered { held, done }, Some((held_rx, done_tx)))
    } else {
        (Window::Raced, None)
    };
    let maker = {
        let (s, t, j, h) = (shared.clone(), table.clone(), jobs.clone(), heads.clone());
        thread::spawn(move || hot_create_payer(&s, &t, &j, &h, hj, window))
    };
    let closer = {
        let (r, t, j, h) = (reg.clone(), table.clone(), jobs.clone(), heads.clone());
        thread::spawn(move || {
            if let Some((held, _)) = &turn {
                held.recv().unwrap();
            }
            let other = close_job_and_make_another(&r, &t, &j, &h, hj);
            if let Some((_, done)) = &turn {
                done.send(()).unwrap();
            }
            other
        })
    };
    let made = maker.join().unwrap();
    let other = closer.join().unwrap();
    let j = jobs.lock().unwrap();
    // (the job made after the close: nothing of the creation is charged to it, whether or not it reused the old job's slot)
    assert_eq!(
        j.usage(other).unwrap().get(Resource::Objects),
        0,
        "a hot creation charged a job its caller held no handle to"
    );
    match made {
        Ok(Some(charged)) => {
            assert_eq!(charged, job, "the job the handle named is charged");
            assert_ne!(other, job, "the held job's slot was reused");
            assert_eq!(j.usage(job).unwrap().get(Resource::Objects), 2);
        }
        Ok(None) => {}
        Err(s) => assert_eq!(s, abi::status::Status::BadHandle),
    }
}

/// T346 (OD160): schedules known to show a planted fault, run before the random search so that the fault's negative control is caught on every run,
/// not on most. Each seed is one schedule of shuttle's random scheduler: the one it prints as "failing seed" when a run catches the fault, replayed with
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

#[test]
fn a_hot_creation_charges_the_job_its_handle_named_or_answers_bad_handle() {
    // (`fault-hot-payer-unheld`)
    // (T356: the window the control needs, in every schedule; then the search over the orders the two threads can take)
    shuttle::check_random(|| payer_model(true), 100);
    shuttle::check_random(|| payer_model(false), 3000);
}

// ---------------------------------------------------------------------------------------------------------------------------------------------
// Lock-free admission beside the full path's (review of OSP5, finding 4).

/// The objects the stand-in for the kernel's backstop leaves above the setup's: the cap is exact (ORG2: no slack), so the lock-free creations and the full
/// path's tickets together may make this many, and no more.
const ABOVE: usize = 3;

/// The objects the setup makes on the full path (they stay).
const SETUP: usize = 12;

/// The cap's check, at any moment: the live objects and the promised ones are admitted by one compare-and-swap against the cap, so the one word never passes
/// it (ORG2).
fn full_audit(r: &kcore::object::Registry<kcore::ipc::KObj>) {
    assert!(
        r.admitted() <= r.cap(),
        "admitted {} past the cap {}",
        r.admitted(),
        r.cap()
    );
}

/// What a full-path creator made: its koids, the slots of its tickets and the objects, to be released once every thread has ended.
#[derive(Default)]
struct FullMade {
    koids: Vec<u64>,
    slots: Vec<u32>,
    objs: Vec<ObjId>,
}

/// The full path's creating calls, **with no lock of the registry's** (ORG2, K1): tickets taken (`reserve_for`: the admission against the cap, a slot from the
/// hart's cache, a koid), a moment in which the other threads run on (shuttle's atomics are not the registry's, so the moment is a yield), the object made in
/// the ticket (`create_charged`); a promise made and, later, the promised object made (`promise`, `create_promised`); a creation that is refused leaves no
/// ticket and nothing admitted. Each step is followed by the audit.
fn full_creator(reg: Arc<kcore::ipc::KOwned>) -> FullMade {
    let r = &reg.reg;
    let mut made = FullMade::default();
    for round in 0..2u64 {
        let mut t = SlotTickets::new();
        if r.reserve_for(&mut t, 1).is_ok() {
            made.slots.push(t.first().unwrap().index());
            full_audit(r);
            thread::yield_now();
            let o = r.create_charged(
                &mut t,
                KObj::Vmo(
                    VmoRef {
                        id: 8 + round,
                        uid: 8 + round,
                    },
                    0,
                ),
                None,
            );
            assert!(t.is_empty(), "the ticket was used");
            made.koids.push(r.shared().koid_of(o).unwrap());
            made.objs.push(o);
            full_audit(r);
        } else {
            assert!(t.is_empty(), "a refused call holds no ticket");
        }
    }
    let promised = r.promise().ok();
    full_audit(r);
    thread::yield_now();
    if let Some(p) = promised {
        made.slots.push(p.index());
        let o = r.create_promised(p, KObj::Vmo(VmoRef { id: 9, uid: 9 }, 0), None);
        made.koids.push(r.shared().koid_of(o).unwrap());
        made.objs.push(o);
        full_audit(r);
    }
    made
}

/// A hot maker: two events made (each may be refused at the mark: `Full`, nothing changed), then closed. The koids it made.
fn hot_maker(shared: Arc<Shared<KObj>>, jobs: Arc<Mutex<Jobs>>, ep: Payer) -> Vec<u64> {
    let timers = TimerSet::new();
    let table = Mutex::new(HandleTable::new(8));
    let mut ledger = Ledger::of(jobs);
    let mut ans = Answer::new();
    let mut hs = Vec::new();
    let mut koids = Vec::new();
    for _ in 0..2 {
        let Ok(mut room) = CreateRoom::one(&shared) else {
            continue;
        };
        let mut t = table.lock().unwrap();
        let mut v = view(&shared, &timers, &mut ans);
        if let Ok(h) = hot::event_create(&mut v, &mut t, &mut room, ep, &mut ledger) {
            koids.push(shared.koid_of(t.get(h).unwrap().obj).unwrap());
            hs.push(h);
        }
    }
    for h in hs {
        let mut t = table.lock().unwrap();
        let mut v = view(&shared, &timers, &mut ans);
        let mut c = hot::Closed::default();
        hot::close(&mut v, &mut t, h, &mut c).unwrap();
        if let Some(c) = c.credit {
            kcore::ipc::apply_credit(&mut ledger, c);
        }
    }
    koids
}

fn admission_model() {
    let mut reg = kcore::ipc::KOwned::new();
    let jobs = Jobs::new();
    let job = jobs.create(JobId::ROOT, Limits::UNLIMITED).unwrap();
    let ep = jobs.admit(job, abi::deny::EVENT).unwrap();
    reg.reg.bind_ledger_late(&jobs);
    let mut lt = HandleTable::new(16);
    let mut koids = Vec::new();
    for _ in 0..SETUP {
        let h = event_create(&mut reg.cx(), &mut lt).unwrap();
        koids.push(reg.koid(lt.get(h).unwrap().obj).unwrap());
    }
    // (a few above the setup: the cap is the mark that binds; a pass is asked for, so the collector's threshold, which the cap lowers, does not send the
    // creations to the full path)
    reg.reg
        .set_caps(reg.live() + ABOVE, abi::limits::MAX_IPC_BYTES);
    reg.reg.want_pass();
    full_audit(&reg);
    let shared = reg.shared().clone();
    let reg = Arc::new(reg);
    let jobs = Arc::new(Mutex::new(jobs));
    let mut hot_ts = Vec::new();
    for _ in 0..2 {
        let (s, j) = (shared.clone(), jobs.clone());
        hot_ts.push(thread::spawn(move || hot_maker(s, j, ep)));
    }
    let fulls: Vec<_> = (0..2)
        .map(|_| {
            let r = reg.clone();
            thread::spawn(move || full_creator(r))
        })
        .collect();
    let mut hot_made = 0;
    for t in hot_ts {
        let k = t.join().unwrap();
        hot_made += k.len();
        koids.extend(k);
    }
    let mut slots = Vec::new();
    let mut objs = Vec::new();
    for f in fulls {
        let m = f.join().unwrap();
        koids.extend(m.koids);
        slots.extend(m.slots);
        objs.extend(m.objs);
    }
    let n = koids.len();
    koids.sort_unstable();
    koids.dedup();
    assert_eq!(koids.len(), n, "a koid was handed out twice");
    let n = slots.len();
    slots.sort_unstable();
    slots.dedup();
    assert_eq!(slots.len(), n, "a slot was handed to two tickets at once");
    let mut ids: Vec<u32> = objs.iter().map(|o| o.to_words()[0] as u32).collect();
    let n = ids.len();
    ids.sort_unstable();
    ids.dedup();
    assert_eq!(ids.len(), n, "a slot holds two live objects");
    let mut reg = Arc::try_unwrap(reg).ok().unwrap();
    full_audit(&reg.reg);
    assert!(
        reg.live() <= SETUP + ABOVE,
        "live {} past the cap",
        reg.live()
    );
    for o in objs {
        reg.cx().release(o);
    }
    let _ = reg.cx().take_cleanups();
    let _ = hot_made;
    assert_eq!(
        reg.live(),
        SETUP,
        "every object made was destroyed (the setup's are left)"
    );
    assert_eq!(reg.promised(), 0);
    assert_eq!(reg.admitted(), SETUP, "an admission was not given back");
    assert_eq!(
        jobs.lock()
            .unwrap()
            .usage(job)
            .unwrap()
            .get(Resource::Objects),
        0
    );
}

#[test]
fn lock_free_admission_beside_the_full_path_keeps_the_cap_exact_and_no_slot_twice() {
    // (`fault-stash-shared`)
    known_schedules(admission_model, &[5449523075355051981, 668672879415579160]);
    shuttle::check_random(admission_model, 3000);
}

// ---------------------------------------------------------------------------------------------------------------------------------------------
// A hot creation racing a sweep's start (SW1, review of OSP5, finding 4).

/// The collector: a sweep begun with its roots pending (`sweep_begin_pending`), the maker's table shaded under its lock (the table's mutex stands in
/// for both the caller's `HT` and the kernel's wait for every epoch section to end before the roots are read: a hot creation places and inserts in
/// one hold of it, as the kernel does in one `HT` and one pin), the roots declared done and the sweep run to its end, under the stand-in for
/// `OBJ0`.
fn collector(reg: Arc<Mutex<kcore::ipc::KOwned>>, table: Arc<Mutex<HandleTable>>) {
    let mut r = reg.lock().unwrap();
    assert!(r.sweep_begin_pending());
    drop(r);
    thread::yield_now();
    {
        let roots: Vec<ObjId> = table.lock().unwrap().objects().collect();
        let mut r = reg.lock().unwrap();
        for id in roots {
            r.sweep_root(id);
        }
        r.sweep_roots_done();
    }
    for _ in 0..64 {
        let mut r = reg.lock().unwrap();
        if let kcore::object::SweepStep::Done(_) = r.sweep_step(4) {
            let _ = r.cx().take_cleanups();
            return;
        }
    }
    panic!("the sweep did not end in 64 slices");
}

fn sweep_model() {
    let mut reg = kcore::ipc::KOwned::new();
    let jobs = Jobs::new();
    let job = jobs.create(JobId::ROOT, Limits::UNLIMITED).unwrap();
    let ep = jobs.admit(job, abi::deny::EVENT).unwrap();
    let cp = jobs.admit(job, abi::deny::CHANNEL).unwrap();
    reg.reg.bind_ledger_late(&jobs);
    let shared = reg.shared().clone();
    let reg = Arc::new(Mutex::new(reg));
    let table = Arc::new(Mutex::new(HandleTable::new(16)));
    let jobs = Arc::new(Mutex::new(jobs));
    let col = {
        let (r, t) = (reg.clone(), table.clone());
        thread::spawn(move || collector(r, t))
    };
    {
        let timers = TimerSet::new();
        let mut ledger = Ledger::of(jobs.clone());
        let mut ans = Answer::new();
        for i in 0..2 {
            let mut t = table.lock().unwrap();
            let mut v = view(&shared, &timers, &mut ans);
            if i == 0 {
                let mut room = CreateRoom::one(&shared).unwrap();
                hot::event_create(&mut v, &mut t, &mut room, ep, &mut ledger).unwrap();
            } else {
                let mut room = CreateRoom::channel(&shared).unwrap();
                hot::channel_create(&mut v, &mut t, &mut room, cp, &mut ledger).unwrap();
            }
            drop(t);
            thread::yield_now();
        }
    }
    col.join().unwrap();
    let r = reg.lock().unwrap();
    let t = table.lock().unwrap();
    for id in t.objects() {
        assert!(
            r.with_obj(id, |_| ()).is_some(),
            "the sweep freed an object a hot creation made and inserted (SW1)"
        );
    }
    assert_eq!(r.live(), 3, "nothing reachable was freed");
}

#[test]
fn a_hot_creation_racing_a_sweeps_start_is_never_freed() {
    shuttle::check_random(sweep_model, 3000);
}
