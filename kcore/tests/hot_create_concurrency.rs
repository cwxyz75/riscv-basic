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
//!   RUSTFLAGS="--cfg shuttle" cargo test -p kcore --release --test hot_create_concurrency --target-dir target/shuttle
#![cfg(shuttle)]

use abi::Handle;
use kcore::handle::HandleTable;
use kcore::ipc::hot::{self, CreateRoom};
use kcore::ipc::{event_create, KObj, Kobjs};
use kcore::job::{JobId, Jobs, JobsAt, Limits, Payer, Resource};
use kcore::object::{ObjId, Shared};
use kcore::observe::{Answer, View};
use kcore::timer::TimerSet;
use shuttle::sync::Mutex;
use shuttle::thread;
use std::sync::Arc;

/// The ledger behind the checker's mutex: taken around each use (`JobsAt::with`), as the kernel's `JOBS` is.
struct Ledger(Arc<Mutex<Jobs>>);

impl JobsAt for Ledger {
    #[allow(clippy::panic)] // INVARIANT: the hot calls reach the ledger only through `with`
    fn ledger(&mut self) -> &mut Jobs {
        panic!("the model's ledger is reached through `with`")
    }
    fn with(&mut self, f: &mut dyn FnMut(&mut Jobs)) {
        let mut g = self.0.lock().unwrap();
        f(&mut g);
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
    let mut ledger = Ledger(jobs);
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
        hot::event_signal(&mut v, &table, ev, 0, 1 << (24 + round)).unwrap();
        ans.clear();
    }
}

fn model() {
    let mut reg = Kobjs::new();
    let mut jobs = Jobs::new();
    let job = jobs.create(JobId::ROOT, Limits::UNLIMITED).unwrap();
    let cp = jobs.admit(job, abi::deny::CHANNEL).unwrap();
    let ep = jobs.admit(job, abi::deny::EVENT).unwrap();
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
