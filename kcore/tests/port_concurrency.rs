//! Ports under shuttle (OF3): two producers that queue user packets, a signaller that raises and lowers the events a port binds, a closer that closes one of
//! the bound events, and two consumers that poll the port, against the real `kcore::ipc` port with its ready list and reverse index. Each step is one
//! critical section under the object lock (a mutex here), with the commit the kernel runs at the end of every section (`sync_ports`, then the wake of a
//! registered waiter), and the threads yield between sections, so the interleavings are the kernel's.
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
use shuttle::sync::{Arc, Mutex};
use shuttle::thread;

const MASK: u32 = 1 << 24;
const PRODUCERS: u64 = 2;
const PER_PRODUCER: u64 = 2;

struct Dom {
    reg: Kobjs,
    table: HandleTable,
    jobs: Jobs,
    port: Handle,
    events: Vec<Handle>,
    /// Consumers registered as waiting (found the port empty).
    waiting: usize,
    /// (key, first payload byte) of every packet delivered.
    packets: Vec<(u64, u8)>,
    signals: usize,
}

impl Dom {
    /// The end of every critical section: the kernel's commit.
    fn commit(&mut self) {
        ipc::sync_ports(&mut self.reg);
        let readable =
            ipc::signals_of(&self.reg, &self.table, self.port).unwrap() & signals::READABLE != 0;
        if readable {
            self.waiting = 0; // the waiter is woken (it polls again)
        }
        let po = self.table.get(self.port).unwrap().obj;
        ipc::port_audit(&self.reg, po).unwrap();
        assert!(
            !(self.waiting > 0 && readable),
            "a registered waiter and a readable port after a commit: a lost wakeup"
        );
    }
}

fn consumer(d: Arc<Mutex<Dom>>, rounds: usize) {
    for _ in 0..rounds {
        {
            let mut g = d.lock().unwrap();
            let Dom {
                reg,
                table,
                jobs,
                port,
                ..
            } = &mut *g;
            match ipc::port_poll_one_in(reg, table, *port, jobs, true).unwrap() {
                Some(PortItem::User { key, payload }) => {
                    assert!(payload.iter().all(|&b| b == payload[0]), "a torn payload");
                    g.packets.push((key, payload[0]));
                }
                Some(PortItem::Signal { observed, .. }) => {
                    assert_eq!(observed, MASK);
                    g.signals += 1;
                }
                // empty: register as a waiter under the same lock as the check (the wait table's check-and-register)
                None => g.waiting += 1,
            }
            g.commit();
        }
        thread::yield_now();
    }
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
    let mut reg = Kobjs::new();
    let mut table = HandleTable::new(256);
    let (port, events) = {
        let mut q = ipc::Quota::new(&mut jobs, Payer::unpoliced(job));
        let port = ipc::port_create_in(&mut reg, &mut table, &mut q).unwrap();
        let events: Vec<Handle> = (0..2)
            .map(|_| ipc::event_create_in(&mut reg, &mut table, &mut q).unwrap())
            .collect();
        (port, events)
    };
    for (i, &e) in events.iter().enumerate() {
        ipc::port_bind_flags_in(
            &mut reg,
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
        waiting: 0,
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
                    ipc::port_queue_in(reg, table, *port, p, [tag; 32], jobs).unwrap();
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
                    ipc::event_signal(reg, table, events[0], clear, set).unwrap();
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
            table.close(reg, events[1]).unwrap();
            g.commit();
        }));
    }
    for _ in 0..2 {
        let d = d.clone();
        ts.push(thread::spawn(move || consumer(d, 5)));
    }
    for t in ts {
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
            ipc::port_poll_one_in(&mut dom.reg, &dom.table, dom.port, &mut dom.jobs, true).unwrap()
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
        let _ = dom.table.close(&mut dom.reg, e);
    }
    dom.table.close(&mut dom.reg, dom.port).unwrap();
    ipc::settle(&mut dom.reg, &mut dom.jobs);
    assert_eq!(dom.reg.meter(), 0, "the meter after everything closed");
    let used = dom.jobs.usage(job).unwrap().get(Resource::IpcBytes);
    assert_eq!(used, 0, "the queued-data charge after everything closed");
}

#[test]
fn packets_signals_and_closes_interleave_without_loss_or_duplication() {
    shuttle::check_random(run_once, 3000);
}
