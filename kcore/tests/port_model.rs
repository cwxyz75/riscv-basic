//! Ports (OF3, W-SPEC 2 and 3, T220): user packets and ready bindings are one first-come order, and a poll takes the oldest. A random run against an independent
//! reference model (a list of what is waiting, each entry stamped with the step it joined at), with the ready list checked against the scan of the bindings after
//! every step (P1), the charge exact, and the fairness property (a binding that stays ready is reported again only after every other ready binding).
//!
//! What the model does not copy is the kernel's structure: it has no slab, no links and no index. Its order is by **epoch** (the step a thing became ready
//! at, or was reported at): the kernel may report any of the things that joined at one step first (a touched object tells its bindings in the order of its index),
//! and must report a thing of an earlier epoch before any of a later one.
//!
//! Each mutation the tests must catch is a feature of `kcore` (`fault-port-packet-twice`, `fault-port-no-credit`, `fault-port-binding-starves`), run by
//! `make os-models`; the model test fails with each.
mod common;
use abi::rights::Rights;
use abi::signals;
use abi::status::Status;
use abi::Handle;
use common::{Rng, SEEDS, STEPS};
use kcore::handle::HandleTable;
use kcore::ipc::{self, PortItem, PACKET_COST};
use kcore::job::{JobId, Jobs, Limits, Payer, Resource, UNLIMITED};

const MASK: u32 = 1 << 24;
const BIND_COST: u64 = ipc::BINDING_COST as u64;
const EVENTS: usize = 5;

/// One binding in the model.
#[derive(Clone)]
struct MBind {
    key: u64,
    ev: usize,
    oneshot: bool,
    armed: bool,
    /// The handle (0 or 1 of the event) the binding was made through.
    via: usize,
}

/// One thing waiting to be reported: a user packet or a ready binding, and when it joined (the epoch).
#[derive(Clone)]
struct Ent {
    packet: Option<[u8; 32]>,
    key: u64,
    epoch: (u64, u64),
}

struct Ev {
    on: bool,
    /// Which of its two handles are open.
    open: [bool; 2],
}

impl Ev {
    fn alive(&self) -> bool {
        self.open[0] || self.open[1]
    }
}

struct Model {
    evs: Vec<Ev>,
    binds: Vec<MBind>,
    fifo: Vec<Ent>,
    limit: u64,
    /// The port has made its index of keys (its first binding): `KEYS_FLOOR_BYTES` is charged with it and kept until the port goes (IPK4).
    keyed: bool,
}

impl Model {
    fn used(&self) -> u64 {
        self.binds.len() as u64 * BIND_COST
            + if self.keyed { ipc::KEYS_FLOOR_BYTES } else { 0 }
            + self.fifo.iter().filter(|e| e.packet.is_some()).count() as u64 * PACKET_COST as u64
    }
    fn ready(&self, b: &MBind) -> bool {
        b.armed && self.evs[b.ev].alive() && self.evs[b.ev].on
    }
    /// The kernel's commit (what settling does): a binding that is ready and not waiting joins at epoch `(step, 0)`; one that is waiting and is not ready leaves.
    fn commit(&mut self, step: u64) {
        let binds = self.binds.clone();
        for b in &binds {
            let waiting = self
                .fifo
                .iter()
                .any(|e| e.packet.is_none() && e.key == b.key);
            let ready = self.ready(b);
            if ready && !waiting {
                self.fifo.push(Ent {
                    packet: None,
                    key: b.key,
                    epoch: (step, 0),
                });
            } else if !ready && waiting {
                self.fifo.retain(|e| e.packet.is_some() || e.key != b.key);
            }
        }
    }
    /// The bindings of dead objects go (every call that looks at the bindings prunes first), with their entries.
    fn prune(&mut self) {
        let dead: Vec<u64> = self
            .binds
            .iter()
            .filter(|b| !self.evs[b.ev].alive())
            .map(|b| b.key)
            .collect();
        self.binds.retain(|b| !dead.contains(&b.key));
        self.fifo
            .retain(|e| e.packet.is_some() || !dead.contains(&e.key));
    }
    fn readable(&self) -> bool {
        !self.fifo.is_empty()
    }
    /// The entries of the earliest epoch.
    fn heads(&self) -> Vec<usize> {
        let Some(min) = self.fifo.iter().map(|e| e.epoch).min() else {
            return Vec::new();
        };
        (0..self.fifo.len())
            .filter(|&i| self.fifo[i].epoch == min)
            .collect()
    }
}

struct World {
    reg: kcore::ipc::KOwned,
    table: HandleTable,
    jobs: Jobs,
    job: JobId,
    port: Handle,
    /// A handle to the port without WRITE.
    port_ro: Handle,
    evh: Vec<[Handle; 2]>,
}

fn limits(ipc_bytes: u64) -> Limits {
    Limits {
        ipc_bytes,
        ..Limits::UNLIMITED
    }
}

fn world(limit: u64) -> (World, Model) {
    let mut jobs = Jobs::new();
    let job = jobs.create(JobId::ROOT, limits(limit)).unwrap();
    let mut own_reg = kcore::ipc::KOwned::new();
    let mut reg = own_reg.cx();
    reg.obs_enable().unwrap();
    let mut table = HandleTable::new(4000);
    let (port, evh) = {
        let mut q = ipc::Quota::new(&mut jobs, Payer::unpoliced(job));
        let port = ipc::port_create_in(&mut reg, &mut table, &mut q).unwrap();
        let mut evh = Vec::new();
        for _ in 0..EVENTS {
            let h0 = ipc::event_create_in(&mut reg, &mut table, &mut q).unwrap();
            evh.push(h0);
        }
        (port, evh)
    };
    let evh: Vec<[Handle; 2]> = evh
        .into_iter()
        .map(|h0| {
            let h1 = table.duplicate(&mut reg, h0, Rights::EVENT).unwrap();
            [h0, h1]
        })
        .collect();
    let port_ro = table
        .duplicate(&mut reg, port, Rights(Rights::WAIT.0 | Rights::MANAGE.0))
        .unwrap();
    let m = Model {
        evs: (0..EVENTS)
            .map(|_| Ev {
                on: false,
                open: [true, true],
            })
            .collect(),
        binds: Vec::new(),
        fifo: Vec::new(),
        keyed: false,
        limit,
    };
    (
        World {
            reg: own_reg,
            table,
            jobs,
            job,
            port,
            port_ro,
            evh,
        },
        m,
    )
}

impl World {
    fn port_obj(&self) -> kcore::object::ObjId {
        self.table.get(self.port).unwrap().obj
    }
    fn used(&self) -> u64 {
        self.jobs.usage(self.job).unwrap().get(Resource::IpcBytes)
    }
    /// The commit: what the kernel does at the end of every critical section.
    fn commit(&mut self) {}
}

fn payload(rng: &mut Rng) -> [u8; 32] {
    let mut p = [0u8; 32];
    for b in &mut p {
        *b = rng.below(256) as u8;
    }
    p
}

/// After every step: the audit (the slab, the list, the dead chain, the index), P1 (the list equals the scan, which equals the model's idea of ready), the charge
/// and the meter equal the model's, and the port's signal says what the model says, before the commit and after it.
fn check(w: &mut World, m: &Model, step: u64, seed: u64, what: &str) {
    let ctx = format!("seed {seed}, step {step} after {what}");
    let po = w.port_obj();
    // before the commit: the signal is worked out from the bindings and the packets, and must already be right
    assert_eq!(
        ipc::signals_of(&w.reg.reg, &w.table, w.port).unwrap() & signals::READABLE != 0,
        m.readable(),
        "{ctx}: the port's READABLE before the commit"
    );
    w.commit();
    ipc::audit_bound_index(&w.reg.reg).unwrap_or_else(|e| panic!("{ctx}: {e}"));
    // P1: the list (bindings only) equals the scan, and both equal the model's ready bindings
    let mut listed: Vec<u64> = ipc::port_ready_list(&w.reg.reg, po)
        .iter()
        .filter(|(p, _)| !p)
        .map(|&(_, k)| k)
        .collect();
    let mut scanned = ipc::port_scan_ready(&w.reg.reg, po);
    let mut model_ready: Vec<u64> = m
        .binds
        .iter()
        .filter(|b| m.ready(b))
        .map(|b| b.key)
        .collect();
    listed.sort_unstable();
    scanned.sort_unstable();
    model_ready.sort_unstable();
    assert_eq!(listed, scanned, "{ctx}: P1, the list against the scan");
    assert_eq!(listed, model_ready, "{ctx}: the list against the model");
    // the whole list is the model's fifo: the same entries, and in epoch order (what joined earlier comes first)
    let list = ipc::port_ready_list(&w.reg.reg, po);
    assert_eq!(list.len(), m.fifo.len(), "{ctx}: the list's length");
    let mut epochs = Vec::new();
    for &(is_packet, key) in &list {
        let e = m
            .fifo
            .iter()
            .find(|e| e.packet.is_some() == is_packet && e.key == key && !epochs.contains(&e.epoch))
            .or_else(|| {
                m.fifo
                    .iter()
                    .find(|e| e.packet.is_some() == is_packet && e.key == key)
            })
            .unwrap_or_else(|| {
                panic!("{ctx}: the list names ({is_packet}, {key}), the model has no such entry")
            });
        epochs.push(e.epoch);
    }
    // (packets may share a key; the epochs are compared as a sequence)
    assert!(
        epochs.windows(2).all(|p| p[0].0 <= p[1].0),
        "{ctx}: the list is not oldest first: {list:?} at {epochs:?}"
    );
    assert_eq!(
        ipc::signals_of(&w.reg.reg, &w.table, w.port).unwrap() & signals::READABLE != 0,
        m.readable(),
        "{ctx}: the port's READABLE"
    );
    assert_eq!(
        w.used(),
        m.used(),
        "{ctx}: the job's queued-data charge ({} bindings, {} packets)",
        m.binds.len(),
        m.fifo.iter().filter(|e| e.packet.is_some()).count()
    );
    assert_eq!(
        w.reg.cx().queued_bytes_scan() as u64,
        m.used(),
        "{ctx}: the system meter"
    );
}

/// Take what the kernel took and check it against the model: oldest first (an item of the earliest epoch, a tie in any order), each binding at most once per
/// call, a binding that stays ready goes behind everything waiting, a one-shot disarms, a user packet is taken exactly once. Returns the model's items taken.
fn model_poll(
    m: &mut Model,
    got: &[PortItem],
    max: usize,
    user_ok: bool,
    step: u64,
    ctx: &str,
) -> Result<(), Status> {
    let n = m.fifo.len().min(max);
    let mut taken = 0usize;
    for i in 0..n {
        let heads = m.heads();
        if heads.is_empty() {
            break;
        }
        let head_is_packet = m.fifo[heads[0]].packet.is_some();
        if head_is_packet && !user_ok {
            // the packet stays queued; the call took what came before it, and is BUFFER_TOO_SMALL if that was nothing
            assert_eq!(
                got.len(),
                taken,
                "{ctx}: stopped before a packet that does not fit"
            );
            return if taken == 0 {
                Err(Status::BufferTooSmall)
            } else {
                Ok(())
            };
        }
        let Some(item) = got.get(i) else {
            panic!(
                "{ctx}: the kernel took {} items, the model {}",
                got.len(),
                n
            );
        };
        let pick = heads
            .iter()
            .copied()
            .find(|&h| match (item, &m.fifo[h].packet) {
                (PortItem::User { key, payload }, Some(p)) => *key == m.fifo[h].key && payload == p,
                (PortItem::Signal { key, observed }, None) => {
                    *key == m.fifo[h].key && *observed == MASK
                }
                _ => false,
            });
        let Some(pick) = pick else {
            panic!(
                "{ctx}: item {i} is {item:?}; the oldest of the model are {:?}",
                heads
                    .iter()
                    .map(|&h| (m.fifo[h].packet.is_some(), m.fifo[h].key, m.fifo[h].epoch))
                    .collect::<Vec<_>>()
            );
        };
        let e = m.fifo.remove(pick);
        taken += 1;
        if e.packet.is_none() {
            let b = m.binds.iter_mut().find(|b| b.key == e.key).unwrap();
            if b.oneshot {
                b.armed = false;
            } else {
                // a binding that stays ready goes behind everything that was waiting, and behind what this call reported before it
                m.fifo.push(Ent {
                    packet: None,
                    key: e.key,
                    epoch: (step, 1 + i as u64),
                });
            }
        }
    }
    assert_eq!(got.len(), taken, "{ctx}: the number of items");
    Ok(())
}

fn run(seed: u64) {
    let mut rng = Rng::new(seed);
    let limit = match seed % 3 {
        0 => UNLIMITED,
        1 => 640,
        _ => 1400,
    };
    let (mut w, mut m) = world(limit);
    let mut next_key = 1u64;
    for step in 1..=STEPS {
        let what: String;
        match rng.below(16) {
            // bind a new key to an event, level or one-shot, through one of its two handles
            0..=2 => {
                m.commit(step);
                w.commit();
                let ev = rng.below(EVENTS as u64) as usize;
                let via = rng.below(2) as usize;
                let oneshot = rng.chance(30);
                let key = if rng.chance(10) && !m.binds.is_empty() {
                    m.binds[rng.below(m.binds.len() as u64) as usize].key
                } else {
                    next_key += 1;
                    next_key
                };
                what = format!("bind {key} ev {ev} via {via} oneshot {oneshot}");
                let flags = if oneshot { abi::port_flags::ONESHOT } else { 0 };
                let r = ipc::port_bind_flags_in(
                    &mut w.reg.cx(),
                    &w.table,
                    w.port,
                    w.evh[ev][via],
                    u64::from(MASK),
                    key,
                    flags,
                    &mut w.jobs,
                );
                if m.evs[ev].open[via] {
                    m.prune(); // (the call looked at the port's dead bindings before it charged)
                }
                if !m.evs[ev].open[via] {
                    // (refused at the handle, before the port looks at its dead bindings)
                    assert_eq!(r, Err(Status::BadHandle), "seed {seed} step {step}: {what}");
                } else if m.binds.iter().any(|b| b.key == key) {
                    assert_eq!(
                        r,
                        Err(Status::InvalidArgs),
                        "seed {seed} step {step}: {what}"
                    );
                } else if m.used() + BIND_COST + if m.keyed { 0 } else { ipc::KEYS_FLOOR_BYTES }
                    > m.limit
                {
                    assert_eq!(r, Err(Status::Quota), "seed {seed} step {step}: {what}");
                } else {
                    assert_eq!(r, Ok(()), "seed {seed} step {step}: {what}");
                    m.keyed = true;
                    m.binds.push(MBind {
                        key,
                        ev,
                        oneshot,
                        armed: true,
                        via,
                    });
                }
            }
            // unbind
            3 => {
                m.commit(step);
                w.commit();
                m.prune();
                let key = if m.binds.is_empty() || rng.chance(15) {
                    9999
                } else {
                    m.binds[rng.below(m.binds.len() as u64) as usize].key
                };
                what = format!("unbind {key}");
                let r = ipc::port_unbind_in(&mut w.reg.cx(), &w.table, w.port, key, &mut w.jobs);
                if m.binds.iter().any(|b| b.key == key) {
                    assert_eq!(r, Ok(()), "seed {seed} step {step}: {what}");
                    m.binds.retain(|b| b.key != key);
                    m.fifo.retain(|e| e.packet.is_some() || e.key != key);
                } else {
                    assert_eq!(
                        r,
                        Err(Status::InvalidArgs),
                        "seed {seed} step {step}: {what}"
                    );
                }
            }
            // re-arm
            4 | 5 => {
                m.commit(step);
                w.commit();
                m.prune();
                let key = if m.binds.is_empty() || rng.chance(10) {
                    9999
                } else {
                    m.binds[rng.below(m.binds.len() as u64) as usize].key
                };
                what = format!("rearm {key}");
                let r = ipc::port_rearm_in(&mut w.reg.cx(), &w.table, w.port, key, &mut w.jobs);
                if let Some(b) = m.binds.iter_mut().find(|b| b.key == key) {
                    assert_eq!(r, Ok(()), "seed {seed} step {step}: {what}");
                    b.armed = true;
                } else {
                    assert_eq!(
                        r,
                        Err(Status::InvalidArgs),
                        "seed {seed} step {step}: {what}"
                    );
                }
            }
            // signal an event on or off
            6..=8 => {
                let ev = rng.below(EVENTS as u64) as usize;
                let on = rng.chance(60);
                what = format!("event {ev} {}", if on { "on" } else { "off" });
                let h = if m.evs[ev].open[0] {
                    Some(0)
                } else if m.evs[ev].open[1] {
                    Some(1)
                } else {
                    None
                };
                if let Some(h) = h {
                    let (clear, set) = if on { (0, MASK) } else { (MASK, 0) };
                    ipc::object_signal(&mut w.reg.cx(), &w.table, w.evh[ev][h], clear, set)
                        .unwrap();
                    m.evs[ev].on = on;
                }
            }
            // queue a user packet (through a handle with WRITE, rarely through one without, a bad one or an event)
            9..=11 => {
                let key = rng.below(4);
                let p = payload(&mut rng);
                let kind = rng.below(20);
                what = format!("queue {key}");
                let (h, expect) = match kind {
                    0 => (w.port_ro, Err(Status::AccessDenied)),
                    1 => (Handle(99_999), Err(Status::BadHandle)),
                    2 => (w.evh[0][0], Err(Status::WrongType)),
                    _ => (w.port, Ok(())),
                };
                let r = ipc::port_queue_in(&mut w.reg.cx(), &w.table, h, key, p, &mut w.jobs);
                match expect {
                    Err(e) if kind != 2 || m.evs[0].open[0] => {
                        assert_eq!(r, Err(e), "seed {seed} step {step}: {what}")
                    }
                    Err(_) => {
                        assert_eq!(r, Err(Status::BadHandle), "seed {seed} step {step}: {what}")
                    }
                    Ok(()) => {
                        m.prune(); // (the post looked at the port's dead bindings before it charged)
                        if m.used() + PACKET_COST as u64 > m.limit {
                            assert_eq!(r, Err(Status::Quota), "seed {seed} step {step}: {what}");
                        } else {
                            assert_eq!(r, Ok(()), "seed {seed} step {step}: {what}");
                            m.fifo.push(Ent {
                                packet: Some(p),
                                key,
                                epoch: (step, 0),
                            });
                        }
                    }
                }
            }
            // a poll: one item or a batch, for a record with or without room for a packet's payload
            12..=14 => {
                m.commit(step);
                w.commit();
                m.prune();
                let max = 1 + rng.below(6) as usize;
                let user_ok = !rng.chance(25);
                let single = rng.chance(30);
                what = format!("poll max {max} user_ok {user_ok} single {single}");
                let ctx = format!("seed {seed} step {step}: {what}");
                let (got, status) = if single {
                    match ipc::port_poll_one_in(
                        &mut w.reg.cx(),
                        &w.table,
                        w.port,
                        &mut w.jobs,
                        user_ok,
                    ) {
                        Ok(Some(i)) => (vec![i], None),
                        Ok(None) => (vec![], None),
                        Err(e) => (vec![], Some(e)),
                    }
                } else {
                    match ipc::port_poll_many_in(
                        &mut w.reg.cx(),
                        &w.table,
                        w.port,
                        &mut w.jobs,
                        max,
                        user_ok,
                    ) {
                        Ok(v) => (v, None),
                        Err(e) => (vec![], Some(e)),
                    }
                };
                let r = model_poll(
                    &mut m,
                    &got,
                    if single { 1 } else { max },
                    user_ok,
                    step,
                    &ctx,
                );
                match (r, status) {
                    (Ok(()), None) => {}
                    (Err(e), Some(s)) => assert_eq!(e, s, "{ctx}"),
                    (r, s) => panic!("{ctx}: the model says {r:?}, the kernel {s:?}"),
                }
            }
            // close one handle of an event: the last one kills the event (its bindings die, and are credited at the next look); another leaves it alive and ends the
            // bindings made through that handle (the kernel's commit does that)
            _ => {
                let ev = rng.below(EVENTS as u64) as usize;
                let via = rng.below(2) as usize;
                what = format!("close handle {via} of event {ev}");
                if m.evs[ev].open[via] {
                    w.table.close(&mut w.reg.cx(), w.evh[ev][via]).unwrap();
                    m.evs[ev].open[via] = false;
                    let gone = w.reg.cx().take_gone();
                    // (a commit between the close and the end of the bindings: the port looks at a binding whose handle is gone, and must stay consistent)
                    w.commit();
                    if m.evs[ev].alive() {
                        // (handle_gone notes it only when some port binds the object)
                        let ended: Vec<u64> = m
                            .binds
                            .iter()
                            .filter(|b| b.ev == ev && b.via == via)
                            .map(|b| b.key)
                            .collect();
                        ipc::end_bindings_made_through(&mut w.reg.cx(), &mut w.jobs, &gone);
                        m.binds.retain(|b| !ended.contains(&b.key));
                        m.fifo
                            .retain(|e| e.packet.is_some() || !ended.contains(&e.key));
                    } else {
                        // the object died with its last handle. Usually the note of the gone handle ends the bindings made through it at once; sometimes no note
                        // reaches the port (a teardown that closes handles in bulk): the bindings are then dead, charged until the next look at the port prunes
                        // them (and credits them), and they are not ready meanwhile
                        if rng.chance(50) {
                            ipc::end_bindings_made_through(&mut w.reg.cx(), &mut w.jobs, &gone);
                            let ended: Vec<u64> = m
                                .binds
                                .iter()
                                .filter(|b| b.ev == ev && b.via == via)
                                .map(|b| b.key)
                                .collect();
                            m.binds.retain(|b| !ended.contains(&b.key));
                            m.fifo
                                .retain(|e| e.packet.is_some() || !ended.contains(&e.key));
                        }
                    }
                }
            }
        }
        // (the step's commit: the model's idea of what became ready joins at this step)
        m.commit(step);
        // an unpruned dead binding is still charged; the kernel's list has dropped it, the model has too (not ready)
        check(&mut w, &m, step, seed, &what);
    }
    // the end: close the port; everything it held is credited and the meter is empty
    w.table.close(&mut w.reg.cx(), w.port).unwrap();
    w.table.close(&mut w.reg.cx(), w.port_ro).unwrap();
    assert_eq!(
        w.reg.cx().queued_bytes_scan(),
        0,
        "seed {seed}: the meter after the port is gone"
    );
    // (the events are charged objects too: only the queued data is compared)
    assert_eq!(
        w.jobs.usage(w.job).unwrap().get(Resource::IpcBytes),
        0,
        "seed {seed}: the queued-data charge after the port is gone"
    );
}

#[test]
fn random_ports_agree_with_the_model_and_p1_holds_after_every_step() {
    for seed in 0..SEEDS {
        run(seed);
    }
}

/// The signal is exact before the commit, too: a port is READABLE when one of its bindings is ready or a packet waits, worked out from the bindings while
/// touches are still to be noted.
#[test]
fn a_ports_signal_is_exact_before_the_commit() {
    let (mut w, _m) = world(UNLIMITED);
    ipc::port_bind_flags_in(
        &mut w.reg.cx(),
        &w.table,
        w.port,
        w.evh[0][0],
        u64::from(MASK),
        1,
        0,
        &mut w.jobs,
    )
    .unwrap();
    assert_eq!(ipc::signals_of(&w.reg.reg, &w.table, w.port).unwrap(), 0);
    ipc::object_signal(&mut w.reg.cx(), &w.table, w.evh[0][0], 0, MASK).unwrap();
    // no commit yet: the touch is still in the log
    assert_eq!(
        ipc::signals_of(&w.reg.reg, &w.table, w.port).unwrap(),
        signals::READABLE
    );
    w.commit();
    assert_eq!(
        ipc::signals_of(&w.reg.reg, &w.table, w.port).unwrap(),
        signals::READABLE
    );
    ipc::object_signal(&mut w.reg.cx(), &w.table, w.evh[0][0], MASK, 0).unwrap();
    assert_eq!(ipc::signals_of(&w.reg.reg, &w.table, w.port).unwrap(), 0);
    w.commit();
    assert_eq!(ipc::signals_of(&w.reg.reg, &w.table, w.port).unwrap(), 0);
    ipc::port_queue_in(&mut w.reg.cx(), &w.table, w.port, 5, [1; 32], &mut w.jobs).unwrap();
    assert_eq!(
        ipc::signals_of(&w.reg.reg, &w.table, w.port).unwrap(),
        signals::READABLE
    );
}

/// Fairness (W-SPEC 3): with three bindings that stay ready, each is reported exactly once in every three consecutive polls, in the order they became ready, and
/// a binding that joins in the middle is reported after the ones that were waiting. A user packet queued among them is reported in its place, once.
#[test]
fn a_binding_that_stays_ready_is_reported_again_only_after_the_others() {
    let (mut w, _m) = world(UNLIMITED);
    for (i, key) in [10u64, 20, 30].iter().enumerate() {
        ipc::port_bind_flags_in(
            &mut w.reg.cx(),
            &w.table,
            w.port,
            w.evh[i][0],
            u64::from(MASK),
            *key,
            0,
            &mut w.jobs,
        )
        .unwrap();
    }
    // they become ready in the order 2, 0, 1 (one commit after each)
    for i in [2usize, 0, 1] {
        ipc::object_signal(&mut w.reg.cx(), &w.table, w.evh[i][0], 0, MASK).unwrap();
        w.commit();
    }
    let mut seen = Vec::new();
    for _ in 0..9 {
        match ipc::port_poll_one_in(&mut w.reg.cx(), &w.table, w.port, &mut w.jobs, true).unwrap() {
            Some(PortItem::Signal { key, observed }) => {
                assert_eq!(observed, MASK);
                seen.push(key);
            }
            Some(PortItem::User { key, payload }) => {
                assert_eq!(payload, [9; 32]);
                seen.push(key);
            }
            None => panic!("nothing to report"),
        }
        if seen.len() == 4 {
            // queued now: behind the three that are waiting (10, 20, 30, in that order after the fourth report), ahead of everything reported later
            ipc::port_queue_in(&mut w.reg.cx(), &w.table, w.port, 77, [9; 32], &mut w.jobs)
                .unwrap();
        }
    }
    // the order they became ready: 30, 10, 20, then the same again; the packet comes after the three waiting at the time it was queued, once; and the
    // bindings go on in their order behind it
    assert_eq!(seen, [30, 10, 20, 30, 10, 20, 30, 77, 10]);
    // so each ready binding is reported in every window of three polls (no starvation), the packet's turn excepted
    let sig: Vec<u64> = seen.iter().copied().filter(|&k| k != 77).collect();
    for win in sig.windows(3) {
        let mut w3 = win.to_vec();
        w3.sort_unstable();
        w3.dedup();
        assert_eq!(
            w3.len(),
            3,
            "a window of polls missed a ready binding: {sig:?}"
        );
    }
}

/// A user packet is taken exactly once, in order, with its key and payload; it is credited when taken; and a record with no room for the payload leaves it queued.
#[test]
fn a_user_packet_is_taken_once_and_a_short_record_leaves_it_queued() {
    let (mut w, _m) = world(UNLIMITED);
    let p1 = [1u8; 32];
    let mut p2 = [0u8; 32];
    for (i, b) in p2.iter_mut().enumerate() {
        *b = i as u8;
    }
    ipc::port_queue_in(&mut w.reg.cx(), &w.table, w.port, 5, p1, &mut w.jobs).unwrap();
    ipc::port_queue_in(&mut w.reg.cx(), &w.table, w.port, 5, p2, &mut w.jobs).unwrap();
    assert_eq!(w.used(), 2 * PACKET_COST as u64);
    assert_eq!(
        ipc::port_poll_one_in(&mut w.reg.cx(), &w.table, w.port, &mut w.jobs, false),
        Err(Status::BufferTooSmall),
        "no room for the payload: nothing is taken"
    );
    assert_eq!(w.used(), 2 * PACKET_COST as u64);
    let got =
        ipc::port_poll_many_in(&mut w.reg.cx(), &w.table, w.port, &mut w.jobs, 8, true).unwrap();
    assert_eq!(
        got,
        vec![
            PortItem::User {
                key: 5,
                payload: p1
            },
            PortItem::User {
                key: 5,
                payload: p2
            }
        ],
        "in the order queued, each once"
    );
    assert_eq!(w.used(), 0);
    assert_eq!(
        ipc::port_poll_many_in(&mut w.reg.cx(), &w.table, w.port, &mut w.jobs, 8, true).unwrap(),
        vec![]
    );
}

/// A packet is charged when it is queued (QUOTA when the port's job is at its limit, nothing changing), freed with the port (the credit exact), and the right to
/// queue is WRITE.
#[test]
fn a_packet_is_charged_to_the_ports_job_when_queued_and_freed_with_the_port() {
    let (mut w, _m) = world(3 * PACKET_COST as u64 + 10);
    for k in 0..3 {
        ipc::port_queue_in(
            &mut w.reg.cx(),
            &w.table,
            w.port,
            k,
            [k as u8; 32],
            &mut w.jobs,
        )
        .unwrap();
    }
    assert_eq!(w.used(), 3 * PACKET_COST as u64);
    assert_eq!(
        ipc::port_queue_in(&mut w.reg.cx(), &w.table, w.port, 9, [0; 32], &mut w.jobs),
        Err(Status::Quota)
    );
    assert_eq!(w.used(), 3 * PACKET_COST as u64, "nothing changed");
    assert_eq!(
        ipc::port_queue_in(
            &mut w.reg.cx(),
            &w.table,
            w.port_ro,
            9,
            [0; 32],
            &mut w.jobs
        ),
        Err(Status::AccessDenied),
        "WAIT and MANAGE are not the right to queue"
    );
    ipc::audit_bound_index(&w.reg.reg).unwrap();
    // the port goes with its packets: the credit is exact
    w.table.close(&mut w.reg.cx(), w.port).unwrap();
    w.table.close(&mut w.reg.cx(), w.port_ro).unwrap();
    assert_eq!(w.used(), 0);
    assert_eq!(w.reg.cx().queued_bytes_scan(), 0);
}

/// More bound objects touched at once than the log holds: every port looks at all its bindings again before it is used, and the signal is right meanwhile.
#[test]
fn a_log_that_overflows_makes_the_port_look_at_every_binding_again() {
    let mut jobs = Jobs::new();
    let mut own_reg = kcore::ipc::KOwned::new();
    let mut reg = own_reg.cx();
    reg.obs_enable().unwrap();
    let mut table = HandleTable::new(4000);
    let port = ipc::port_create(&mut reg, &mut table).unwrap();
    let n = 600usize;
    let evs: Vec<Handle> = (0..n)
        .map(|_| ipc::event_create(&mut reg, &mut table).unwrap())
        .collect();
    for (i, &e) in evs.iter().enumerate() {
        ipc::port_bind_flags_in(
            &mut reg,
            &table,
            port,
            e,
            u64::from(MASK),
            i as u64,
            0,
            &mut jobs,
        )
        .unwrap();
    }
    for &e in &evs {
        ipc::object_signal(&mut reg, &table, e, 0, MASK).unwrap();
    }
    assert_eq!(
        ipc::signals_of(&reg, &table, port).unwrap(),
        signals::READABLE,
        "right before anything is noted"
    );
    // the commit alone (no port call): the overflow makes every port look at its bindings again at once, and the list is exact for the wait table that follows
    let po = table.get(port).unwrap().obj;
    ipc::port_audit(&reg, po).unwrap();
    assert_eq!(
        ipc::port_ready_list(&reg, po).len(),
        n,
        "every binding is listed after the commit"
    );
    assert_eq!(
        ipc::signals_of(&reg, &table, port).unwrap(),
        signals::READABLE
    );
    let got = ipc::port_poll_many_in(&mut reg, &table, port, &mut jobs, 64, true).unwrap();
    assert_eq!(got.len(), 64);
    let po = table.get(port).unwrap().obj;
    ipc::audit_bound_index(&reg).unwrap();
    assert_eq!(
        ipc::port_ready_list(&reg, po).len(),
        n,
        "every binding is waiting"
    );
    // and one cleared after it: the list follows
    ipc::object_signal(&mut reg, &table, evs[7], MASK, 0).unwrap();
    ipc::audit_bound_index(&reg).unwrap();
    assert_eq!(ipc::port_ready_list(&reg, po).len(), n - 1);
}

/// The cost claim, measured in units of work (`Registry::port_units`): a poll that takes one item costs one unit and a touch of a bound object one unit per binding
/// of it, however many bindings the port holds (the scan this replaces cost one per binding of the port).
#[test]
fn a_poll_and_a_touch_cost_the_same_with_ten_bindings_as_with_ten_thousand() {
    fn cost(n: usize) -> (u64, u64) {
        let mut jobs = Jobs::new();
        let mut own_reg = kcore::ipc::KOwned::new();
        let mut reg = own_reg.cx();
        reg.obs_enable().unwrap();
        let mut table = HandleTable::new(40_000);
        let port = ipc::port_create(&mut reg, &mut table).unwrap();
        let evs: Vec<Handle> = (0..n)
            .map(|_| ipc::event_create(&mut reg, &mut table).unwrap())
            .collect();
        for (i, &e) in evs.iter().enumerate() {
            ipc::port_bind_flags_in(
                &mut reg,
                &table,
                port,
                e,
                u64::from(MASK),
                i as u64,
                0,
                &mut jobs,
            )
            .unwrap();
        }
        // quiet: one signal, noted, then one poll
        let before = reg.port_units();
        ipc::object_signal(&mut reg, &table, evs[n / 2], 0, MASK).unwrap();
        let touch = reg.port_units() - before;
        let before = reg.port_units();
        let got = ipc::port_poll_one_in(&mut reg, &table, port, &mut jobs, true).unwrap();
        assert!(matches!(got, Some(PortItem::Signal { .. })));
        let poll = reg.port_units() - before;
        // (the audit's scan is the oracle, and does cost one per binding: it is not counted)
        let po = table.get(port).unwrap().obj;
        ipc::port_audit(&reg, po).unwrap();
        (touch, poll)
    }
    let small = cost(10);
    let big = cost(10_000);
    assert_eq!(
        small, big,
        "units of work for a touch and a poll do not depend on the number of bindings"
    );
    assert_eq!(big, (1, 1));
}

/// A queued packet settles the port: a thread that waits on it is named in the answer of the section, once.
#[test]
fn queueing_a_packet_settles_the_port_so_its_waiters_wake() {
    let (mut w, _m) = world(UNLIMITED);
    let po = w.port_obj();
    w.reg.cx().obs_admit(5).unwrap();
    assert!(w
        .reg
        .cx()
        .obs_register(
            5,
            po,
            kcore::observe::ObsKind::Mask(signals::READABLE),
            kcore::observe::Via::NONE
        )
        .unwrap());
    let n = w.reg.cx().take_notify();
    w.reg.cx().recycle_notify(n);
    ipc::port_queue_in(&mut w.reg.cx(), &w.table, w.port, 1, [0; 32], &mut w.jobs).unwrap();
    let n = w.reg.cx().take_notify();
    assert_eq!(
        n.threads.try_to_vec().unwrap(),
        vec![5],
        "the waiter of the port is woken"
    );
    w.reg.cx().recycle_notify(n);
}

/// WN3: a poll over the registry's own view is not refused for the dead bindings one call's pruning leaves (it prunes at most `RELEASE_UNITS`): it takes
/// what is ready, the one live binding, with dead ones still to prune; and a dead binding left so is no key to `port_rearm` or `port_unbind`.
#[test]
fn a_poll_of_a_port_with_more_dead_bindings_than_one_call_prunes_is_not_refused() {
    // (each call below prunes `RELEASE_UNITS`: enough for the three of them to leave some)
    let n = 3 * kcore::object::RELEASE_UNITS + 50;
    let mut jobs = Jobs::new();
    let mut own_reg = kcore::ipc::KOwned::new();
    let mut reg = own_reg.cx();
    reg.obs_enable().unwrap();
    let mut table = HandleTable::new(4000);
    let port = ipc::port_create(&mut reg, &mut table).unwrap();
    let live = ipc::event_create(&mut reg, &mut table).unwrap();
    let evs: Vec<Handle> = (0..n)
        .map(|_| ipc::event_create(&mut reg, &mut table).unwrap())
        .collect();
    for (key, &e) in evs.iter().chain([&live]).enumerate() {
        ipc::port_bind_flags_in(
            &mut reg,
            &table,
            port,
            e,
            u64::from(MASK),
            key as u64,
            0,
            &mut jobs,
        )
        .unwrap();
    }
    for e in evs {
        table.close(&mut reg, e).unwrap();
    }
    while !reg.release_step(kcore::object::RELEASE_UNITS) {}
    ipc::object_signal(&mut reg, &table, live, 0, MASK).unwrap();
    let got = ipc::port_poll_many_in(&mut reg, &table, port, &mut jobs, 8, true).unwrap();
    assert!(
        matches!(got[..], [PortItem::Signal { key, .. }] if key == n as u64),
        "the live binding: {got:?}"
    );
    // (the chain is newest first or oldest first: a key from each end, one of them still dead and unpruned)
    for key in [0, n as u64 - 1] {
        assert_eq!(
            ipc::port_rearm_in(&mut reg, &table, port, key, &mut jobs),
            Err(Status::InvalidArgs),
            "rearm of dead key {key}"
        );
        assert_eq!(
            ipc::port_unbind_in(&mut reg, &table, port, key, &mut jobs),
            Err(Status::InvalidArgs),
            "unbind of dead key {key}"
        );
    }
    let po = table.get(port).unwrap().obj;
    ipc::port_audit(&reg, po).unwrap();
}
