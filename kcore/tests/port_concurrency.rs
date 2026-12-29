//! Ports under shuttle (OF3): two producers that queue user packets, a signaller that raises and lowers the events a port binds, a closer that closes one of
//! the bound events, and two consumers that poll the port, against the real `kcore::ipc` port with its ready list and reverse index. Each step is one
//! critical section under the object lock (a mutex here), with the commit the kernel runs at the end of every section (the answer of the section: the wake of a
//! registered observer), and the threads yield between sections, so the interleavings are the kernel's.
//!
//! Whatever the schedule: every packet is delivered exactly once with its own payload (P1's list never hands one out twice, a poll never loses one), a
//! consumer that found nothing and registered is woken by the commit that makes the port readable (no lost wakeup: after every section, a registered waiter
//! implies the port is not readable), the audit (slab, list, dead chain, index) holds after every section, and when the port and the events are closed the
//! queued-data charge and the meter are zero (every packet and binding is credited exactly once).
//!
//! The `..._racing_the_ports_death_...` models add: a port's last handle closed while an unbind, a prune, a post or a poll runs, and its job's queued-data
//! charge is exactly what it was without the port.
//!
//! Run with
//!   RUSTFLAGS="--cfg shuttle" cargo test -p kcore --release --test port_concurrency --target-dir target/shuttle
//! Without the cfg this file is empty. The negative controls (`make os-models`): `fault-port-packet-twice` (a packet that stays queued after it was taken)
//! and `fault-port-no-credit` (a taken packet that is not credited) must each fail it.
#![cfg(shuttle)]

use abi::signals;
use abi::Handle;
use kcore::handle::HandleTable;
use kcore::hview::Lookup;
use kcore::ipc::{self, PortItem};
use kcore::job::{JobId, Jobs, Limits, Payer, Resource};
use kcore::observe::{ObsKind, Via};
use shuttle::sync::{Arc, Mutex};
use shuttle::thread;

const MASK: u32 = 1 << 24;
const PRODUCERS: u64 = 2;
const PER_PRODUCER: u64 = 2;

struct Dom {
    reg: kcore::ipc::KOwned,
    table: HandleTable,
    jobs: Jobs,
    port: Handle,
    events: Vec<Handle>,
    /// Which consumers (ids 1 and 2) are parked (registered as pollers of the port).
    parked: [bool; 2],
    /// Consumers that have used their rounds (they poll no more).
    finished: [bool; 2],
    /// Every producer is done: a parked consumer has nothing more to wait for and ends.
    stop: bool,
    /// Consumers released by a commit that have not polled yet (a woken thread always polls).
    owes: [bool; 2],
    /// (key, first payload byte) of every packet delivered.
    packets: Vec<(u64, u8)>,
    signals: usize,
}

impl Dom {
    /// The end of every critical section: the kernel takes the answer (the observers a mutation of the section satisfied) and wakes them.
    fn commit(&mut self) {
        let n = self.reg.cx().take_notify();
        for sl in n.threads.slices() {
            for &t in sl {
                self.parked[t as usize - 1] = false;
                self.owes[t as usize - 1] = true;
            }
        }
        self.reg.cx().recycle_notify(n);
        let readable =
            ipc::signals_of(&self.reg, &self.table, self.port).unwrap() & signals::READABLE != 0;
        let po = self.table.get(self.port).unwrap().obj;
        ipc::port_audit(&self.reg, po).unwrap();
        // no lost wakeup: the port wakes one poller at a time and that poller passes the baton on by polling, so with something to take and a poller parked
        // there must be a consumer awake (not parked, not finished) to poll; if every live consumer is parked, the commit lost the wake
        let awake = (0..2).any(|i| !self.parked[i] && !self.finished[i]);
        assert!(
            !(readable && self.parked.iter().any(|&p| p) && !awake),
            "every live consumer is parked and the port is readable after a commit: a lost wakeup"
        );
    }
}

/// A consumer polls `polls` times. One that finds nothing parks (registered in the wait table) and runs no more until a commit releases it, and a released one
/// polls at once, as a woken thread does (it never leaves without polling, which would drop the baton); one that is still parked when every producer is done ends.
fn consumer(d: Arc<Mutex<Dom>>, id: u64, polls: usize) {
    let mut done = 0;
    loop {
        {
            let mut g = d.lock().unwrap();
            if done >= polls && !g.owes[id as usize - 1] && !g.parked[id as usize - 1] {
                break;
            }
            if g.parked[id as usize - 1] {
                if g.stop {
                    break;
                }
                drop(g);
                thread::yield_now();
                continue;
            }
            done += 1;
            // (woken by the port: its grant is used by this poll, and given up once the poll is made)
            let granted = g.owes[id as usize - 1];
            g.owes[id as usize - 1] = false;
            let Dom {
                reg,
                table,
                jobs,
                port,
                ..
            } = &mut *g;
            let po = table.get(*port).unwrap().obj;
            match ipc::port_poll_one_in(&mut reg.cx(), table, *port, jobs, true).unwrap() {
                Some(PortItem::User { key, payload }) => {
                    assert!(payload.iter().all(|&b| b == payload[0]), "a torn payload");
                    g.packets.push((key, payload[0]));
                }
                Some(PortItem::Signal { observed, .. }) => {
                    assert_eq!(observed, MASK);
                    g.signals += 1;
                }
                // empty: register as a poller under the same lock as the check (the wait table's check-and-register)
                None => {
                    g.reg.cx().obs_admit(id).unwrap();
                    g.reg
                        .cx()
                        .obs_register(id, po, ObsKind::Poller(signals::READABLE), Via::NONE)
                        .unwrap();
                    g.parked[id as usize - 1] = true;
                }
            }
            if granted {
                let po = g.table.get(g.port).unwrap().obj;
                let rec = g.reg.reg.obs_rec_of(id).unwrap();
                // (a record filed again just above returned the grant when it was filed: `forget`)
                let none = kcore::portwait::Assoc::new();
                if !g.parked[id as usize - 1] && g.reg.cx().view().port_waiter_leave(rec, &none) {
                    g.reg.cx().view().port_finish(po, &none, true, true, false);
                }
            }
            g.commit();
        }
        thread::yield_now();
    }
    d.lock().unwrap().finished[id as usize - 1] = true;
}

fn run_once() {
    let mut jobs = Jobs::new();
    let job = jobs
        .create(
            JobId::ROOT,
            Limits {
                ipc_bytes: 10_000,
                ..Limits::UNLIMITED
            },
        )
        .unwrap();
    let mut reg = kcore::ipc::KOwned::new();
    reg.cx().obs_enable().unwrap();
    let mut table = HandleTable::new(256);
    let (port, events) = {
        let mut q = ipc::Quota::new(&mut jobs, Payer::unpoliced(job));
        let port = ipc::port_create_in(&mut reg.cx(), &mut table, &mut q).unwrap();
        let events: Vec<Handle> = (0..2)
            .map(|_| ipc::event_create_in(&mut reg.cx(), &mut table, &mut q).unwrap())
            .collect();
        (port, events)
    };
    for (i, &e) in events.iter().enumerate() {
        ipc::port_bind_flags_in(
            &mut reg.cx(),
            &table,
            port,
            e,
            u64::from(MASK),
            100 + i as u64,
            0,
            &mut jobs,
        )
        .unwrap();
    }
    let d = Arc::new(Mutex::new(Dom {
        reg,
        table,
        jobs,
        port,
        events,
        parked: [false; 2],
        finished: [false; 2],
        stop: false,
        owes: [false; 2],
        packets: Vec::new(),
        signals: 0,
    }));
    let mut ts = Vec::new();
    for p in 0..PRODUCERS {
        let d = d.clone();
        ts.push(thread::spawn(move || {
            for i in 0..PER_PRODUCER {
                {
                    let mut g = d.lock().unwrap();
                    let Dom {
                        reg,
                        table,
                        jobs,
                        port,
                        ..
                    } = &mut *g;
                    let tag = (p * 16 + i) as u8;
                    ipc::port_queue_in(&mut reg.cx(), table, *port, p, [tag; 32], jobs).unwrap();
                    g.commit();
                }
                thread::yield_now();
            }
        }));
    }
    {
        let d = d.clone();
        ts.push(thread::spawn(move || {
            for on in [true, false, true] {
                {
                    let mut g = d.lock().unwrap();
                    let Dom {
                        reg, table, events, ..
                    } = &mut *g;
                    let (clear, set) = if on { (0, MASK) } else { (MASK, 0) };
                    ipc::object_signal(&mut reg.cx(), table, events[0], clear, set).unwrap();
                    g.commit();
                }
                thread::yield_now();
            }
        }));
    }
    {
        let d = d.clone();
        ts.push(thread::spawn(move || {
            thread::yield_now();
            let mut g = d.lock().unwrap();
            let Dom {
                reg, table, events, ..
            } = &mut *g;
            // the bound object dies: its binding is dead, pruned (and credited) at the next look
            table.close(&mut reg.cx(), events[1]).unwrap();
            g.commit();
        }));
    }
    let consumers: Vec<_> = (1..=2)
        .map(|id| {
            let d = d.clone();
            thread::spawn(move || consumer(d, id, 6))
        })
        .collect();
    for t in ts {
        t.join().unwrap();
    }
    d.lock().unwrap().stop = true;
    for t in consumers {
        t.join().unwrap();
    }
    // drain what is left (a level binding that stays ready is reported again and again: stop once no packet is left), then everything closes
    let mut g = d.lock().unwrap();
    let dom = &mut *g;
    for _ in 0..64 {
        let po = dom.table.get(dom.port).unwrap().obj;
        if !ipc::port_ready_list(&dom.reg, po)
            .iter()
            .any(|&(is_packet, _)| is_packet)
        {
            break;
        }
        if let Some(PortItem::User { key, payload }) =
            ipc::port_poll_one_in(&mut dom.reg.cx(), &dom.table, dom.port, &mut dom.jobs, true)
                .unwrap()
        {
            dom.packets.push((key, payload[0]));
        }
    }
    let mut sent: Vec<(u64, u8)> = (0..PRODUCERS)
        .flat_map(|p| (0..PER_PRODUCER).map(move |i| (p, (p * 16 + i) as u8)))
        .collect();
    sent.sort_unstable();
    let mut got = dom.packets.clone();
    got.sort_unstable();
    assert_eq!(got, sent, "every packet is delivered exactly once");
    // close everything: every charge is credited exactly once
    for e in dom.events.clone() {
        let _ = dom.table.close(&mut dom.reg.cx(), e);
    }
    dom.table.close(&mut dom.reg.cx(), dom.port).unwrap();
    assert_eq!(
        dom.reg.queued_bytes_scan(),
        0,
        "the meter after everything closed"
    );
    let used = dom.jobs.usage(job).unwrap().get(Resource::IpcBytes);
    assert_eq!(used, 0, "the queued-data charge after everything closed");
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

#[test]
fn packets_signals_and_closes_interleave_without_loss_or_duplication() {
    // (`fault-port-packet-twice`, `fault-port-no-credit`, `fault-port-no-binder-wake`)
    known_schedules(
        run_once,
        &[
            12347908851227108612,
            13518589855558649087,
            11809916025807189773,
            12676826318669571093,
            11985071089277640020,
            14207243169925783938,
        ],
    );
    shuttle::check_random(run_once, 3000);
}

// ---- ORG2 (P2a-P2e): the port bindings' two-step pairs with no lock of the registry's ----
//
// The bind, the unbind, the rearm and the prune run over a **view** of the registry's shared part, one per thread (as the kernel's calls will once `OBJ0`
// is gone): nothing here serialises two calls but the object locks and the port's `PORTQ` that the code itself takes. One thread closes the last handle of
// a bound event through the registry (a mutex that only that thread takes), which leaves a dead binding for the pruners.

use kcore::object::{ObjId, PairTo, Shared};
use kcore::observe::{Answer, View};
use kcore::timer::TimerSet;

struct Bound {
    reg: Arc<Mutex<kcore::ipc::KOwned>>,
    shared: Arc<Shared<ipc::KObj>>,
    table: Arc<Mutex<HandleTable>>,
    port: ObjId,
    /// The events the bindings name (two): the first stays, the last handle of the second is closed by a thread of the model.
    events: [ObjId; 2],
    /// The handle of the second event.
    doomed: Handle,
}

/// `f` over a view of the caller's own (a call with no registry lock).
fn view_run<R>(
    shared: &Shared<ipc::KObj>,
    f: impl FnOnce(&mut View<'_, ipc::KObj>, &mut Jobs) -> R,
) -> R {
    let timers = TimerSet::new();
    let mut jobs = Jobs::new();
    let mut ans = Answer::new();
    ans.fit(shared).unwrap();
    let mut view = View::new(shared, &timers, &mut ans);
    f(&mut view, &mut jobs)
}

fn bound_world() -> Bound {
    let mut reg = kcore::ipc::KOwned::new();
    reg.cx().obs_enable().unwrap();
    let mut table = HandleTable::new(16);
    let mut jobs = Jobs::new();
    let (port, e0, e1) = {
        let mut q = ipc::Quota::uncharged(&mut jobs);
        let port = ipc::port_create_in(&mut reg.cx(), &mut table, &mut q).unwrap();
        let e0 = ipc::event_create_in(&mut reg.cx(), &mut table, &mut q).unwrap();
        let e1 = ipc::event_create_in(&mut reg.cx(), &mut table, &mut q).unwrap();
        (port, e0, e1)
    };
    let ids = [table.get(e0).unwrap().obj, table.get(e1).unwrap().obj];
    let po = table.get(port).unwrap().obj;
    let shared = reg.shared().clone();
    Bound {
        reg: Arc::new(Mutex::new(reg)),
        shared,
        table: Arc::new(Mutex::new(table)),
        port: po,
        events: ids,
        doomed: e1,
    }
}

fn bind(
    shared: &Shared<ipc::KObj>,
    port: ObjId,
    obj: ObjId,
    key: u64,
) -> Result<(), abi::status::Status> {
    view_run(shared, |v, jobs| {
        ipc::port_bind_core(
            v,
            jobs,
            &PairTo::new(obj, port),
            (1, key),
            u64::from(MASK),
            key,
            0,
        )
    })
}

fn unbind(shared: &Shared<ipc::KObj>, port: ObjId, key: u64) -> Result<(), abi::status::Status> {
    view_run(shared, |v, jobs| ipc::port_unbind_core(v, jobs, port, key))
}

fn rearm(shared: &Shared<ipc::KObj>, port: ObjId, key: u64) -> Result<(), abi::status::Status> {
    view_run(shared, |v, jobs| ipc::port_rearm_core(v, jobs, port, key))
}

/// What every model ends with: the port's audit (slab, list, dead chain, key index, and each binding named by its object's list), no binding left on a
/// freed slot, no insert that found no reserved room, and, once every key is unbound, nothing of a binding on the meter (the keys' floor stays with the port) and nothing in any object's list.
fn bound_ends(w: &Bound, keys: &[u64]) {
    let shared = &*w.shared;
    for &k in keys {
        let _ = unbind(shared, w.port, k);
    }
    view_run(shared, |v, jobs| ipc::prune_port(v, jobs, w.port));
    let g = w.reg.lock().unwrap();
    ipc::port_audit(&g, w.port).unwrap();
    assert_eq!(
        g.bound_short_inserts(),
        0,
        "a binding found no room reserved for it"
    );
    assert_eq!(
        g.bound_pairs(),
        0,
        "an object's list still names a binding the port ended"
    );
    // (the port keeps its index of keys, and the charge for it, until the port goes (IPK4): nothing of any binding is left on the meter, but the floor may be)
    let meter = g.queued_bytes_scan();
    assert!(
        meter == 0 || meter == ipc::KEYS_FLOOR_BYTES as usize,
        "the meter after every binding ended: {meter}, not 0 or the keys' floor"
    );
}

/// P2a, P2b: two binders of **one key** (to two events, so the object's room is no help): exactly one is refused (INVALID_ARGS), the port holds one binding
/// of that key and the audit holds. Negative control `fault-bind-check-apart`: the key looked at in a take of its own before the one that makes the binding,
/// so both pass the look and the port holds two bindings of one key.
fn two_binders_one_key() {
    let w = bound_world();
    let ts: Vec<_> = (0..2)
        .map(|i| {
            let shared = w.shared.clone();
            let (port, obj) = (w.port, w.events[i]);
            thread::spawn(move || bind(&shared, port, obj, 7))
        })
        .collect();
    let rs: Vec<_> = ts.into_iter().map(|t| t.join().unwrap()).collect();
    assert_eq!(
        rs.iter().filter(|r| r.is_ok()).count(),
        1,
        "exactly one bind of one key is made: {rs:?}"
    );
    assert!(rs.contains(&Err(abi::status::Status::InvalidArgs)));
    bound_ends(&w, &[7]);
}

/// P2b: two binders of **one object** (two keys): each holds a unit of room of its own, so no insert finds the room another's reserve made already used.
fn two_binders_one_object() {
    let w = bound_world();
    let ts: Vec<_> = (0..2u64)
        .map(|i| {
            let shared = w.shared.clone();
            let (port, obj) = (w.port, w.events[0]);
            thread::spawn(move || bind(&shared, port, obj, 10 + i).unwrap())
        })
        .collect();
    for t in ts {
        t.join().unwrap();
    }
    bound_ends(&w, &[10, 11]);
}

/// P2c, P2d, P2e: a binding of key 7 is bound, unbound and bound again by one thread while another unbinds and rearms it; a third closes the last handle of the
/// second event (its binding, key 8, is left dead); a fourth prunes and binds a third key (which prunes first) and unbinds the dead one. Whatever the order:
/// the audit holds (no binding on a freed slot, none named twice), nothing is credited twice (the meter ends at 0) and no object's list names an ended binding.
fn bind_unbind_rearm_prune() {
    let w = bound_world();
    bind(&w.shared, w.port, w.events[0], 7).unwrap();
    bind(&w.shared, w.port, w.events[1], 8).unwrap();
    let mut ts = Vec::new();
    {
        let (shared, port, obj) = (w.shared.clone(), w.port, w.events[0]);
        ts.push(thread::spawn(move || {
            let _ = unbind(&shared, port, 7);
            let _ = bind(&shared, port, obj, 7);
        }));
    }
    {
        let (shared, port) = (w.shared.clone(), w.port);
        ts.push(thread::spawn(move || {
            let _ = rearm(&shared, port, 7);
            let _ = unbind(&shared, port, 7);
        }));
    }
    {
        let (reg, table, doomed) = (w.reg.clone(), w.table.clone(), w.doomed);
        ts.push(thread::spawn(move || {
            let mut g = reg.lock().unwrap();
            let mut t = table.lock().unwrap();
            t.close(&mut g.cx(), doomed).unwrap();
            let n = g.cx().take_notify();
            g.cx().recycle_notify(n);
        }));
    }
    {
        let (shared, port, obj) = (w.shared.clone(), w.port, w.events[0]);
        ts.push(thread::spawn(move || {
            view_run(&shared, |v, jobs| ipc::prune_port(v, jobs, port));
            let _ = bind(&shared, port, obj, 9);
            let _ = unbind(&shared, port, 8);
        }));
    }
    for t in ts {
        t.join().unwrap();
    }
    bound_ends(&w, &[7, 8, 9]);
}

#[test]
fn two_binds_of_one_key_make_one_binding() {
    // (`fault-bind-check-apart`)
    known_schedules(
        two_binders_one_key,
        &[5571153162272116910, 189340937228365894],
    );
    shuttle::check_random(two_binders_one_key, 3000);
}

#[test]
fn two_binds_of_one_object_each_have_room() {
    shuttle::check_random(two_binders_one_object, 3000);
}

#[test]
fn bind_unbind_rearm_and_prune_of_one_key_leave_no_stale_binding() {
    shuttle::check_random(bind_unbind_rearm_prune, 3000);
}

// ---- A port destroyed while a call charges or credits its queued data: every charge is credited exactly once ----

/// The one handle of the port as a call resolved it before another thread closed it (a hot call's look holds no lock and no reference).
struct Resolved {
    handle: Handle,
    entry: kcore::handle::Entry,
    table: u64,
}

impl Lookup for Resolved {
    fn get(&self, h: Handle) -> Result<kcore::handle::Entry, abi::status::Status> {
        if h == self.handle {
            Ok(self.entry)
        } else {
            Err(abi::status::Status::BadHandle)
        }
    }

    fn id(&self) -> u64 {
        self.table
    }
}

/// A hot call made (it took or left something) or refused only because the port had gone.
fn gone_or_done(r: Result<usize, kcore::ipc::HotError>) -> bool {
    matches!(
        r,
        Ok(_) | Err(kcore::ipc::HotError::Status(abi::status::Status::BadHandle))
    )
}

const OTHER: u64 = 50_000;

/// A port charged to a job, with a user packet queued, a binding of key 7 (of a live event) and one of key 8, whose event is closed (with `dead` the binding
/// is left dead, not yet pruned). One thread closes the port's last handle while another runs `end` over a view (no registry lock). Whatever the order, the job's queued-data
/// charge ends at what it was without the port. (What this pins: a charge read off the object's slot, or given back after the take of `PORTQ` that removed what it paid for, was
/// lost when the destruction came between, one `BINDING_COST` or `PACKET_COST` charged for good.)
fn a_port_dies_under(dead: bool, end: fn(&mut View<'_, ipc::KObj>, &mut Jobs, &Resolved, ObjId)) {
    let mut jobs = Jobs::new();
    let job = jobs
        .create(
            JobId::ROOT,
            Limits {
                ipc_bytes: 100_000,
                ..Limits::UNLIMITED
            },
        )
        .unwrap();
    let mut reg = kcore::ipc::KOwned::new();
    reg.cx().obs_enable().unwrap();
    let mut table = HandleTable::new(16);
    let (port, e0, e1) = {
        let mut q = ipc::Quota::new(&mut jobs, Payer::unpoliced(job));
        let port = ipc::port_create_in(&mut reg.cx(), &mut table, &mut q).unwrap();
        let e0 = ipc::event_create_in(&mut reg.cx(), &mut table, &mut q).unwrap();
        let e1 = ipc::event_create_in(&mut reg.cx(), &mut table, &mut q).unwrap();
        (port, e0, e1)
    };
    for (e, key) in [(e0, 7), (e1, 8)] {
        ipc::port_bind_flags_in(
            &mut reg.cx(),
            &table,
            port,
            e,
            u64::from(MASK),
            key,
            0,
            &mut jobs,
        )
        .unwrap();
    }
    // (a post prunes first, and a hot post or poll of a port with a dead binding is the full path's: `dead` says which is left)
    if !dead {
        table.close(&mut reg.cx(), e1).unwrap();
    }
    ipc::port_queue_in(
        &mut reg.cx(),
        &table,
        port,
        1,
        [0; abi::port_packet::PAYLOAD_BYTES],
        &mut jobs,
    )
    .unwrap();
    if dead {
        table.close(&mut reg.cx(), e1).unwrap();
    }
    // (something else of the job's, so that a credit too many shows as a credit too few does)
    jobs.charge(job, Resource::IpcBytes, OTHER).unwrap();
    let entry = table.get(port).unwrap();
    let resolved = Resolved {
        handle: port,
        entry,
        table: Lookup::id(&table),
    };
    let po = entry.obj;
    let shared = reg.shared().clone();
    let reg = Arc::new(Mutex::new((reg, table)));
    let ender = {
        let (shared, mut jobs) = (shared.clone(), jobs.clone());
        thread::spawn(move || {
            let timers = TimerSet::new();
            let mut ans = Answer::new();
            ans.fit(&shared).unwrap();
            let mut view = View::new(&shared, &timers, &mut ans);
            end(&mut view, &mut jobs, &resolved, po);
        })
    };
    let closer = {
        let reg = reg.clone();
        thread::spawn(move || {
            let mut g = reg.lock().unwrap();
            let (reg, table) = &mut *g;
            table.close(&mut reg.cx(), port).unwrap();
        })
    };
    ender.join().unwrap();
    closer.join().unwrap();
    let used = jobs.usage(job).unwrap().get(Resource::IpcBytes);
    assert_eq!(used, OTHER, "the queued-data charge of a destroyed port");
}

#[test]
fn an_unbind_racing_the_ports_death_credits_once() {
    shuttle::check_random(
        || {
            a_port_dies_under(true, |v, jobs, _, port| {
                let _ = ipc::port_unbind_core(v, jobs, port, 7);
            })
        },
        3000,
    );
}

#[test]
fn a_prune_racing_the_ports_death_credits_once() {
    shuttle::check_random(
        || a_port_dies_under(true, |v, jobs, _, port| ipc::prune_port(v, jobs, port)),
        3000,
    );
}

#[test]
fn a_post_racing_the_ports_death_is_charged_and_credited_once() {
    shuttle::check_random(
        || {
            a_port_dies_under(false, |v, jobs, table, _| {
                // (posted, or the port had gone at the look; never refused otherwise, or the model would test nothing)
                let r = ipc::hot::port_queue(
                    v,
                    table,
                    table.handle,
                    2,
                    [0; abi::port_packet::PAYLOAD_BYTES],
                    jobs,
                );
                assert!(gone_or_done(r.map(|()| 1)));
            })
        },
        3000,
    );
}

#[test]
fn a_poll_racing_the_ports_death_credits_once() {
    shuttle::check_random(
        || {
            a_port_dies_under(false, |v, jobs, table, _| {
                let mut round = ipc::hot::PollRound::EMPTY;
                let r = ipc::hot::port_poll(
                    v,
                    table,
                    table.handle,
                    (4, true),
                    &mut round,
                    jobs,
                    |_, _| Ok(()),
                    |j| j,
                );
                assert!(gone_or_done(r));
            })
        },
        3000,
    );
}

// ---- A channel end destroyed while its call ends: the staged reply's charge is credited while the end still holds its job ----

/// A call from an end charged to a job that nothing else holds, its reply staged and not read. One thread ends the call (a deadline's, a kill's) while
/// another closes the end's last handle. The job is freed with the end: a credit made after the end's lock let go met a freed record and left the reply's
/// charge on every ancestor for good.
fn a_call_ends_as_its_end_dies() {
    let mut jobs = Jobs::new();
    let job = jobs.create(JobId::ROOT, Limits::UNLIMITED).unwrap();
    let before = jobs.usage(JobId::ROOT).unwrap().get(Resource::IpcBytes);
    let mut reg = kcore::ipc::KOwned::new();
    reg.cx().obs_enable().unwrap();
    let (mut caller, mut server) = (HandleTable::new(8), HandleTable::new(8));
    let (a, hb) = {
        let mut q = ipc::Quota::new(&mut jobs, Payer::unpoliced(job));
        ipc::channel_create_in(&mut reg.cx(), &mut caller, &mut q).unwrap()
    };
    let e = caller.remove_for_transfer(&mut reg, hb).unwrap();
    let b = server.insert(&mut reg, e.obj, e.rights).unwrap();
    reg.cx().obs_admit(1).unwrap();
    let start = kcore::observe::CallStart {
        tid: 1,
        call_no: 1,
        rec: reg.cx().obs_rec_of(1),
        via: Via {
            table: Lookup::id(&caller),
            handle: a.0,
        },
    };
    let id = ipc::channel_write_from(
        &mut reg.cx(),
        &mut caller,
        a,
        b"ask",
        &[],
        &mut jobs,
        Some(start),
    )
    .unwrap();
    ipc::channel_read_in(&mut reg.cx(), &mut server, b, 64, 0, &mut jobs).unwrap();
    ipc::channel_reply_in(
        &mut reg.cx(),
        &mut server,
        b,
        id,
        b"reply",
        &[],
        &mut jobs,
        &mut |_, _| {},
    )
    .unwrap();
    server.close(&mut reg.cx(), b).unwrap();
    // (the creator's own use: the objects alone hold the job from here)
    jobs.release(job);
    let end = caller.get(a).unwrap().obj;
    let shared = reg.shared().clone();
    let reg = Arc::new(Mutex::new((reg, caller)));
    let ender = {
        let (shared, mut jobs) = (shared.clone(), jobs.clone());
        thread::spawn(move || {
            let timers = TimerSet::new();
            let mut ans = Answer::new();
            ans.fit(&shared).unwrap();
            let mut view = View::new(&shared, &timers, &mut ans);
            ipc::call_end(&mut view, end, id, &mut jobs);
        })
    };
    let closer = {
        let reg = reg.clone();
        thread::spawn(move || {
            let mut g = reg.lock().unwrap();
            let (reg, table) = &mut *g;
            table.close(&mut reg.cx(), a).unwrap();
        })
    };
    ender.join().unwrap();
    closer.join().unwrap();
    let after = jobs.usage(JobId::ROOT).unwrap().get(Resource::IpcBytes);
    assert_eq!(after, before, "the queued-data charge left on the root");
}

#[test]
fn a_call_ending_as_its_end_dies_credits_once() {
    // (PCT, not a random walk: the closer's whole destruction must fit between two steps of the ender, which a walk that picks a thread anew at
    // every step all but never does)
    shuttle::check_pct(a_call_ends_as_its_end_dies, 3000, 3);
}
