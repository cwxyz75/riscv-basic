//! AVR1 (OD417): a wait for a page of a pager's VMO has **no deadline**: nothing but an event ends it, so a schedule on which the waiter is never woken is the
//! failure (shuttle reports every thread blocked). The wait is the kernel's own protocol (`kernel/src/user/pagers.rs::pager_wait_page`) over `kcore::pager`'s
//! rules, with a mutex for the pager's `OBJ` and a condition variable with **no timeout** for the thread's sleep (`thread::wait_prepared` with no deadline):
//!
//! * **The waiter**: in one hold of the pager's lock, registered only while the pager is alive (else `PEER_CLOSED` at its begin) and its request linked; the
//!   flush (claim, write with no lock, claim given back; a write the full channel refused stores the flush mark and is tried **once** more); the sleep until its
//!   node has a result.
//! * **The pager's thread** (the reader of the request channel): takes one message (the room), then looks at the mark and flushes if it was set
//!   (`pager_flush_marked`); the request it finds, it answers by supplying the page (the waiters of the page end).
//! * **The close of the pager's reader** (the death): clears `alive`, then ends every waiter.
//!
//! The channel starts full of the pager's earlier messages, so the waiter's request can be written only by the pager's own reads. Every schedule must end the
//! waiter: `Ok` (the page supplied), or `PEER_CLOSED` (a death). Negative controls (must FAIL): `--features fault-pager-no-flush-after-read`, the pager's read
//! never looks at the mark (a request refused for room is written by nobody: the waiter sleeps for ever); `fault-pager-no-again`, the holder of the claim whose retry was
//! refused does not look again for a reader's flush that was turned away while it held the claim (the schedule shuttle found with the first version of the protocol).
//!
//!   cargo test -p ksys --test pager_events   (shuttle is a dependency of the test, not a cfg: ksys itself builds only with std's atomics)
use abi::status::Status;
use kcore::aspace::VmoRef;
use kcore::handle::HandleTable;
use kcore::ipc;
use kcore::pager::{self, ArenaWaiters};
use shuttle::sync::{Condvar, Mutex};
use shuttle::thread;
use std::collections::VecDeque;
use std::sync::Arc;

/// The negative controls (features of ksys).
const NO_FLUSH_AFTER_READ: bool = cfg!(feature = "fault-pager-no-flush-after-read");
/// The channel's room, in messages.
const ROOM: usize = 2;
/// The seed of the random exploration.
const SEED: u64 = 1;

fn vmo() -> VmoRef {
    VmoRef { id: 7, uid: 7 }
}

/// The pager's request channel: the messages queued (the pager's earlier requests are `None`, the waiter's is `Some(page)`).
struct Chan {
    q: VecDeque<Option<u64>>,
    /// The reader's end is closed (the pager's thread has died).
    closed: bool,
}

/// The pager's body under its `OBJ`.
struct Pager {
    alive: bool,
    w: ArenaWaiters,
}

struct World {
    pager: Mutex<Pager>,
    chan: Mutex<Chan>,
    /// The pager's thread sleeps here until a message is queued (or the end closes).
    readable: Condvar,
    /// The waiter's sleep: **no timeout**; woken by whoever ends its node.
    sleeper: (Mutex<()>, Condvar),
}

impl World {
    /// `Env::write`: the request is queued if the channel has room; `Err(ShouldWait)` if it is full, `Err(PeerClosed)` if the reader's end is gone.
    fn write(&self, page: u64) -> Result<(), Status> {
        let mut c = self.chan.lock().unwrap();
        if c.closed {
            return Err(Status::PeerClosed);
        }
        if c.q.len() >= ROOM {
            return Err(Status::ShouldWait);
        }
        c.q.push_back(Some(page));
        self.readable.notify_all();
        Ok(())
    }

    /// Wake the waiter (its node was given a result): the sleeper's flag is the node's result, looked at under the sleeper's mutex.
    fn wake(&self) {
        let _g = self.sleeper.0.lock().unwrap();
        self.sleeper.1.notify_all();
    }

    /// One flush: claim the oldest unsent request (under the pager's lock), write it with no lock held, give the claim back. A refusal for room stores the mark
    /// (once, then the write is tried again once): `Step::Refused` of `ksys::pager::pager_flush`.
    fn flush(&self, mark: &kcore::object::Shared<kcore::ipc::KObj>, user: kcore::object::ObjId) {
        let mut refusals = pager::Refusals::new();
        loop {
            let key = {
                let mut p = self.pager.lock().unwrap();
                if !p.alive {
                    return;
                }
                pager::claim(&mut p.w)
            };
            let Some((v, page)) = key else { return };
            let r = self.write(page);
            let again = {
                let mut p = self.pager.lock().unwrap();
                pager::claim_done(&mut p.w, (v, page), r.is_ok())
            };
            match r {
                Ok(()) => refusals.progress(),
                Err(Status::ShouldWait) => {
                    // (a flusher turned away while this one held the claim (`again`) was a reader's, which made room: this one tries again for it)
                    if !refusals.refused(again) {
                        return;
                    }
                    // (the mark is stored under the pager's lock only while a request is unsent and the pager alive, then the write is tried again)
                    let p = self.pager.lock().unwrap();
                    if p.alive && pager::has_unsent(&p.w) {
                        mark.flush_mark_set(user, 0);
                    }
                }
                Err(_) => return,
            }
        }
    }

    /// The pager's supply of page `page`: the waiters end (the frames moved first: not modelled), the woken thread made runnable after the lock.
    fn supply(&self, page: u64) {
        let n = {
            let mut p = self.pager.lock().unwrap();
            let mut out = [pager::Woken::default(); pager::BATCH];
            pager::end_pages(
                &mut p.w,
                (vmo().uid, page, page + 1),
                pager::encode(Ok(())),
                &mut out,
            )
        };
        if n != 0 {
            self.wake();
        }
    }

    /// The close of the pager's reader: `alive` cleared, then every waiter ended.
    fn death(&self) {
        {
            let mut c = self.chan.lock().unwrap();
            c.closed = true;
            self.readable.notify_all();
        }
        self.pager.lock().unwrap().alive = false;
        let n = {
            let mut p = self.pager.lock().unwrap();
            let mut out = [pager::Woken::default(); pager::BATCH];
            pager::end_all(&mut p.w, pager::encode(Err(Status::PeerClosed)), &mut out)
        };
        if n != 0 {
            self.wake();
        }
    }
}

fn model(with_death: bool) {
    model_n(with_death, 1);
}

/// `n` waiters, each with a request of its own to write (`n` pages), one pager thread that reads them all (each supplied as it is read): the flush of a waiter and of the
/// pager's reads go through the full channel one request at a time, a refusal after a write that went through is a first refusal again (`Refusals::progress`).
fn model_n(with_death: bool, n: usize) {
    let mut own = ipc::KOwned::new();
    let mut table = HandleTable::new(16);
    let mut reg = own.cx();
    let (_k, u) = ipc::channel_create(&mut reg, &mut table).unwrap();
    let user = ipc::channel_end_obj(reg.registry(), &table, u).unwrap();
    let shared = reg.shared().clone();
    let mut w = ArenaWaiters::default();
    let ids: Vec<usize> = (0..n)
        .map(|i| w.make(1 + i as u64, vmo(), i as u64))
        .collect();
    let world = Arc::new(World {
        pager: Mutex::new(Pager { alive: true, w }),
        chan: Mutex::new(Chan {
            q: VecDeque::from([None, None]),
            closed: false,
        }),
        readable: Condvar::new(),
        sleeper: (Mutex::new(()), Condvar::new()),
    });
    // the pager's thread: read, look at the mark, flush; answer a request by supplying its page
    let pager_thread = {
        let (world, shared) = (world.clone(), shared.clone());
        thread::spawn(move || {
            let mut supplied = 0;
            loop {
                // (the read's own order, `Shared::marked_after`: the message leaves the queue, then the mark is looked at)
                let (msg, mark) = shared.marked_after(user, || {
                    let mut c = world.chan.lock().unwrap();
                    loop {
                        if let Some(m) = c.q.pop_front() {
                            break Some(m);
                        }
                        if c.closed {
                            return None;
                        }
                        c = world.readable.wait(c).unwrap();
                    }
                });
                let Some(msg) = msg else { return };
                if !NO_FLUSH_AFTER_READ && mark != 0 {
                    world.flush(&shared, user);
                }
                if let Some(page) = msg {
                    world.supply(page);
                    supplied += 1;
                    if supplied == n {
                        return;
                    }
                }
            }
        })
    };
    let killer = with_death.then(|| {
        let world = world.clone();
        thread::spawn(move || world.death())
    });
    // the waiters: begin, flush, sleep with no deadline until the node has a result
    let waiters: Vec<_> = ids
        .into_iter()
        .map(|id| {
            let (world, shared) = (world.clone(), shared.clone());
            thread::spawn(move || {
                let registered = {
                    let mut p = world.pager.lock().unwrap();
                    if p.alive {
                        pager::link(&mut p.w, id);
                        true
                    } else {
                        false
                    }
                };
                if registered {
                    world.flush(&shared, user);
                    let mut g = world.sleeper.0.lock().unwrap();
                    loop {
                        if world.pager.lock().unwrap().w.result(id) != 0 {
                            break;
                        }
                        g = world.sleeper.1.wait(g).unwrap();
                    }
                    drop(g);
                    let r = world.pager.lock().unwrap().w.result(id);
                    let r = pager::decode(r).unwrap();
                    assert!(
                        r == Ok(()) || (with_death && r == Err(Status::PeerClosed)),
                        "{r:?}"
                    );
                }
            })
        })
        .collect();
    for t in waiters {
        t.join().unwrap();
    }
    if let Some(k) = killer {
        k.join().unwrap();
    }
    // (a pager's thread that was never needed again leaves when the channel closes)
    world.death();
    pager_thread.join().unwrap();
    let _ = reg;
}

fn explore(f: impl Fn() + Send + Sync + 'static) {
    let f = Arc::new(f);
    let (g, h) = (f.clone(), f.clone());
    shuttle::Runner::new(
        shuttle::scheduler::PctScheduler::new_from_seed(0, 3, 300),
        Default::default(),
    )
    .run(move || h());
    // (a fixed seed: the negative controls must be caught on every run, not on 9 in 10 -- `fault-pager-refused-sticky` was missed by the random seeds of CI)
    let n = 5000;
    shuttle::Runner::new(
        shuttle::scheduler::RandomScheduler::new_from_seed(SEED, n),
        Default::default(),
    )
    .run(move || f());
    shuttle::check_pct(move || g(), n, 3);
}

/// With no death: the request is refused for room, marked, and written by the pager's own read; the waiter is woken by the supply, whatever the schedule.
#[test]
#[cfg_attr(
    miri,
    ignore = "shuttle's coroutine stacks (the `generator` crate) call getrlimit and switch stacks, which Miri does not run"
)]
fn a_waiter_with_no_deadline_is_woken_by_the_pagers_read() {
    explore(|| model(false));
}

/// With a death at any point: the waiter is woken by the supply or by the death's end of every waiter, and a wait begun after the death is refused at its begin.
#[test]
#[cfg_attr(
    miri,
    ignore = "shuttle's coroutine stacks (the `generator` crate) call getrlimit and switch stacks, which Miri does not run"
)]
fn a_waiter_with_no_deadline_is_woken_by_a_supply_or_a_death() {
    explore(|| model(true));
}

/// Three waiters and a channel of room for two, already full: the first request written by the pager's read, the second refused and marked (the reader's next read
/// made room and the retry wrote it), the third refused after a write that went through: its mark must be stored again, or no read flushes it and its waiter sleeps for
/// ever (negative control `fault-pager-refused-sticky`; the 130th request of `a_full_pager_channel_is_written_when_the_pager_reads` under load, T382).
#[test]
#[cfg_attr(
    miri,
    ignore = "shuttle's coroutine stacks (the `generator` crate) call getrlimit and switch stacks, which Miri does not run"
)]
fn a_refusal_after_a_write_that_went_through_stores_its_own_mark() {
    explore(|| model_n(false, 3));
}
