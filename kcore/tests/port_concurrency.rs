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
//! Run with
//!   RUSTFLAGS="--cfg shuttle" cargo test -p kcore --release --test port_concurrency --target-dir target/shuttle
//! Without the cfg this file is empty. The negative controls (`make os-models`): `fault-port-packet-twice` (a packet that stays queued after it was taken)
//! and `fault-port-no-credit` (a taken packet that is not credited) must each fail it.
#![cfg(shuttle)]

use abi::signals;
use abi::Handle;
use kcore::handle::HandleTable;
use kcore::ipc::{self, Kobjs, PortItem};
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
                    ipc::event_signal(&mut reg.cx(), table, events[0], clear, set).unwrap();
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
    assert_eq!(dom.reg.meter(), 0, "the meter after everything closed");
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
