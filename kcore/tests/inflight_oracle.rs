//! OSP6 (OD297 layer 3, OD324): the in-flight collector (`kcore::collect::Pass`) against the whole-graph sweep (`Registry::sweep`, MM10, kept as the
//! reference model).
//!
//! Two worlds are driven by the same random operations: channels and events made, messages written (channel ends in other channels' queues
//! included, and call requests), read (whole, too small, by transaction id, with a copy-out that fails and puts the handles back), handles
//! duplicated, closed, tables copied (a process's clone) and drained (a kill), and a holder ("mapping") that keeps an object with a counted
//! reference of its own (a kernel holder that is neither a table nor a queue: INVARIANTS IF1). After every operation:
//! * in both worlds every object's in-flight count is the number of queued entries that name it, and the count of objects in flight is right (the
//!   error paths of write, call and read included: a refusal changes no count);
//! * world A runs a whole in-flight pass, world B a whole sweep from every root (the tables and the mappings): the same objects (by koid) are
//!   left.
//!
//! A second model runs A's pass a unit at a time with operations between its slices (the barrier at work): nothing a table or a mapping names is
//! ever freed, A never frees what B keeps, and the next whole pass agrees with the sweep again.
//!
//! Negative controls (each must fail this file): `fault-uncounted-holder` (the mapping keeps its object with no counted reference: the forgotten
//! holder; its object looks all in flight and a pass frees it), `fault-copy-no-barrier` (a read's take-out, and a table's insert, do not shade what
//! they move: a pass frees what a reader holds).
//!
//!   cargo test -p kcore --test inflight_oracle
mod common;

use abi::status::Status;
use abi::Handle;
use common::Rng;
use kcore::collect::Pass;
use kcore::handle::HandleTable;
use kcore::ipc::{
    channel_create, channel_read, channel_reply_in, channel_write_from, event_create, hot,
    socket_claim_rights, socket_commit_rights, socket_create_rights, socket_dup_entry,
    socket_peek_rights, socket_read, socket_read_rights, socket_write_rights,
};
use kcore::job::Jobs;
use kcore::object::{ObjId, Object, SweepStep};
use std::collections::{BTreeMap, BTreeSet};

/// Writes that carried a handle and went (OQ2): the test asserts the random operations reached the rights paths.
static SENT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

/// Process tables in each world.
const TABLES: usize = 3;

/// The "mapping" holder of the model: a kernel holder that is neither a table nor a queue (IF1's inventory: a reference the kernel keeps, as a call's
/// own reference or the release list's; the kernel's other links are weak and keep nothing). It counts a reference of
/// its own (`retain` when it takes the object, `release` when it lets go), unless the negative control forgets to.
const COUNTED: bool = !cfg!(feature = "fault-uncounted-holder");

struct World {
    reg: kcore::ipc::KOwned,
    tables: Vec<HandleTable>,
    maps: Vec<ObjId>,
    pass: Pass,
    jobs: Jobs,
}

impl World {
    fn new() -> World {
        World {
            reg: kcore::ipc::KOwned::new(),
            tables: (0..TABLES).map(|_| HandleTable::new(48)).collect(),
            maps: Vec::new(),
            pass: Pass::new(),
            jobs: Jobs::new(),
        }
    }

    /// Every root: the tables' objects and the mappings' (live ones).
    fn roots(&self) -> Vec<ObjId> {
        let mut r: Vec<ObjId> = self.tables.iter().flat_map(|t| t.objects()).collect();
        r.extend(
            self.maps
                .iter()
                .copied()
                .filter(|&o| self.reg.reg.is_alive(o)),
        );
        r
    }

    fn koids(&self) -> BTreeSet<u64> {
        self.reg
            .reg
            .live_ids()
            .iter()
            .filter_map(|&id| self.reg.reg.koid(id))
            .collect()
    }

    fn pay(&mut self) {
        let mut n = 0;
        while !self.reg.release_step(kcore::object::RELEASE_UNITS) {
            n += 1;
            assert!(n < 100_000, "owed references are never paid");
        }
    }

    /// A whole in-flight pass, then what it left owed.
    fn inflight_pass(&mut self, budget: usize) -> usize {
        assert!(
            self.reg.collecting(|cx| self.pass.begin(cx)),
            "a pass could not begin"
        );
        let mut n = 0;
        let freed = loop {
            if let SweepStep::Done(f) = self.reg.collecting(|cx| self.pass.step(cx, budget)) {
                break f;
            }
            n += 1;
            assert!(n < 1_000_000, "a pass does not end");
        };
        self.pay();
        freed
    }

    /// A whole sweep from every root (the reference model), then what it left owed.
    fn sweep(&mut self) -> usize {
        let roots = self.roots();
        let freed = self.reg.sweep(&roots);
        self.pay();
        freed
    }

    /// IF1: every live object's in-flight count is the number of queued entries that name it; the count of objects in flight is the number with one.
    fn audit(&self, what: &str) {
        let mut queued: BTreeMap<ObjId, u32> = BTreeMap::new();
        let live = self.reg.reg.live_ids();
        for &id in live.iter() {
            self.reg.reg.with_obj(id, |o| {
                o.held(&mut |r| *queued.entry(r).or_default() += 1);
            });
        }
        let shared = self.reg.reg.shared();
        let mut objs = 0;
        for &id in live.iter() {
            let want = queued.get(&id).copied().unwrap_or(0);
            assert_eq!(
                shared.infl(id),
                want,
                "{what}: the in-flight count of {id:?} is not its queued entries"
            );
            if want > 0 {
                objs += 1;
            }
        }
        assert_eq!(
            shared.inflight(),
            objs,
            "{what}: the count of objects in flight is wrong"
        );
    }

    /// Nothing a table or a mapping names is freed (SW1).
    fn safe(&self, what: &str) {
        for (k, t) in self.tables.iter().enumerate() {
            for o in t.objects() {
                assert!(
                    self.reg.reg.is_alive(o),
                    "{what}: table {k} names {o:?}, which was freed"
                );
            }
        }
        if COUNTED {
            for &o in &self.maps {
                assert!(
                    self.reg.reg.is_alive(o),
                    "{what}: a mapping's object was freed"
                );
            }
        }
    }
}

/// One operation, the same in both worlds: chosen from world A's state, by handle values (the same in both: the tables' operations are the same).
#[derive(Clone, Debug)]
enum Op {
    Channel(usize),
    Event(usize),
    /// Two pairs whose far ends go into each other's queues (one with `give`), then every handle closed: a cycle, holding what it was given.
    Cycle(usize, Vec<Handle>),
    Write {
        t: usize,
        h: Handle,
        data: Vec<u8>,
        give: Vec<Handle>,
        call: bool,
    },
    Read {
        t: usize,
        h: Handle,
        handles: usize,
    },
    /// A reply to the call with id `id` (usually no call: refused, and what it carries closed).
    Reply {
        t: usize,
        h: Handle,
        id: u64,
        give: Vec<Handle>,
    },
    /// A read whose copy-out of the handle numbers fails: its handles go back into the message.
    ReadFails {
        t: usize,
        h: Handle,
    },
    Dup(usize, Handle),
    Close(usize, Handle),
    Kill(usize),
    Clone(usize, usize),
    Map(usize, Handle),
    Unmap(usize),
    /// OQ2: a socket pair made with RIGHTS.
    SockPair(usize),
    /// OQ2: a write that carries `give` (a socket queued in a socket, a socket's own end in itself, a channel end, an event), usually refused: no ring room, a handle that names
    /// nothing, a pair made without rights.
    SockSend {
        t: usize,
        h: Handle,
        give: Handle,
    },
    /// OQ2: a read of up to `max` bytes, with RIGHTS or without (the record's handle closed, or inserted).
    SockRecv {
        t: usize,
        h: Handle,
        max: usize,
        want: bool,
    },
    /// OQ2: a peek with RIGHTS (a duplicate of the record's handle, nothing taken).
    SockPeek {
        t: usize,
        h: Handle,
    },
}

impl Op {
    /// A socket operation: the sliced-pass model leaves them out (an end whose only holder is its own ring is garbage the pass frees while the sweep, which the model runs
    /// after, has not: a write to its peer is then refused in one world and not the other, and the tables go apart). They have a model of their own below.
    fn is_socket(&self) -> bool {
        matches!(
            self,
            Op::SockPair(_) | Op::SockSend { .. } | Op::SockRecv { .. } | Op::SockPeek { .. }
        )
    }
}

fn pick(rng: &mut Rng, t: &HandleTable) -> Handle {
    let v: Vec<Handle> = t.handle_values().collect();
    if v.is_empty() || rng.below(16) == 0 {
        // (a value that names nothing: the error paths)
        return Handle(0x7777);
    }
    v[rng.below(v.len() as u64) as usize]
}

fn choose(rng: &mut Rng, a: &World) -> Op {
    let t = rng.below(TABLES as u64) as usize;
    let table = &a.tables[t];
    match rng.below(21) {
        0 => Op::Channel(t),
        1 => {
            let n = rng.below(3) as usize;
            Op::Cycle(t, (0..n).map(|_| pick(rng, table)).collect())
        }
        2 => Op::Event(t),
        3..=5 => {
            let h = pick(rng, table);
            let n = rng.below(3) as usize;
            let give = (0..n).map(|_| pick(rng, table)).collect();
            let call = rng.below(6) == 0;
            let mut data = (rng.below(3) as u32).to_le_bytes().to_vec();
            data.truncate(if rng.below(4) == 0 { 0 } else { 4 });
            Op::Write {
                t,
                h,
                data,
                give,
                call,
            }
        }
        6 | 7 => Op::Read {
            t,
            h: pick(rng, table),
            handles: rng.below(4) as usize,
        },
        8 => Op::Reply {
            t,
            h: pick(rng, table),
            id: rng.below(3),
            give: Vec::new(),
        },
        9 => Op::ReadFails {
            t,
            h: pick(rng, table),
        },
        10 => Op::Dup(t, pick(rng, table)),
        11 | 12 => Op::Close(t, pick(rng, table)),
        13 => {
            if rng.below(3) == 0 {
                Op::Kill(t)
            } else {
                Op::Clone(t, rng.below(TABLES as u64) as usize)
            }
        }
        14 => Op::Map(t, pick(rng, table)),
        15 => Op::Unmap(rng.below(8) as usize),
        16 => Op::SockPair(t),
        17 | 18 => Op::SockSend {
            t,
            h: pick(rng, table),
            give: pick(rng, table),
        },
        19 => Op::SockRecv {
            t,
            h: pick(rng, table),
            max: 1 + rng.below(4) as usize,
            want: rng.below(3) != 0,
        },
        _ => Op::SockPeek {
            t,
            h: pick(rng, table),
        },
    }
}

fn apply(w: &mut World, op: &Op) {
    match op.clone() {
        Op::Channel(t) => {
            let _ = channel_create(&mut w.reg.cx(), &mut w.tables[t]);
        }
        Op::Event(t) => {
            let _ = event_create(&mut w.reg.cx(), &mut w.tables[t]);
        }
        Op::Cycle(t, mut give) => {
            // (two pairs, each one's far end in the other's queue: a channel's own ends cannot go into it)
            let p = channel_create(&mut w.reg.cx(), &mut w.tables[t]);
            let q = channel_create(&mut w.reg.cx(), &mut w.tables[t]);
            if let (Ok((a1, b1)), Ok((a2, b2))) = (p, q) {
                give.insert(0, b2);
                give.dedup();
                let jobs = &mut w.jobs;
                let _ = channel_write_from(
                    &mut w.reg.cx(),
                    &mut w.tables[t],
                    a1,
                    b"",
                    &give,
                    jobs,
                    None,
                );
                let _ = channel_write_from(
                    &mut w.reg.cx(),
                    &mut w.tables[t],
                    a2,
                    b"",
                    &[b1],
                    jobs,
                    None,
                );
                for h in [a1, a2, b1, b2] {
                    let _ = w.tables[t].close(&mut w.reg.cx(), h);
                }
            }
        }
        Op::Write {
            t,
            h,
            data,
            give,
            call,
        } => {
            let caller = call.then(|| kcore::observe::CallStart {
                tid: 7,
                call_no: 1,
                rec: None,
                via: kcore::observe::Via {
                    table: w.tables[t].id(),
                    handle: h.0,
                },
            });
            let _ = channel_write_from(
                &mut w.reg.cx(),
                &mut w.tables[t],
                h,
                &data,
                &give,
                &mut w.jobs,
                caller,
            );
        }
        Op::Read { t, h, handles } => {
            let _ = channel_read(&mut w.reg.cx(), &mut w.tables[t], h, 64, handles);
        }
        Op::Reply { t, h, id, give } => {
            let _ = channel_reply_in(
                &mut w.reg.cx(),
                &mut w.tables[t],
                h,
                id,
                b"r",
                &give,
                &mut w.jobs,
                &mut |_, _| {},
            );
        }
        Op::ReadFails { t, h } => {
            let r = hot::channel_read(
                &mut w.reg.cx().view(),
                &mut w.tables[t],
                h,
                None,
                (64, 4),
                &mut w.jobs,
                (
                    |_: &[u8]| Ok(()),
                    |hs: &[Handle]| {
                        if hs.is_empty() {
                            Ok(())
                        } else {
                            Err(Status::InvalidArgs)
                        }
                    },
                ),
                &mut |_| {},
            );
            let _ = r;
            w.reg.cx().release_noted();
        }
        Op::Dup(t, h) => {
            let _ = w.tables[t].duplicate(&mut w.reg.cx(), h, abi::rights::Rights::SAME);
        }
        Op::Close(t, h) => {
            let _ = w.tables[t].close(&mut w.reg.cx(), h);
        }
        Op::Kill(t) => {
            // (a process is killed, and another takes its place: a table that never held a handle, which a clone may fill)
            w.tables[t].drain(&mut w.reg.cx());
            w.tables[t] = HandleTable::new(48);
        }
        Op::Clone(from, to) => {
            if from != to && w.tables[to].slot_count() == 0 {
                let (a, b) = if from < to {
                    let (x, y) = w.tables.split_at_mut(to);
                    (&x[from], &mut y[0])
                } else {
                    let (x, y) = w.tables.split_at_mut(from);
                    (&y[0], &mut x[to])
                };
                if b.clone_begin(a.slot_count(), a.handle_limit()).is_ok() && b.is_cloning() {
                    while !b.clone_reserve(|_| Ok(())).unwrap() {}
                    while !b.clone_slice(a, &mut w.reg.cx(), None).unwrap() {}
                }
            }
        }
        Op::Map(t, h) => {
            if let Ok(e) = w.tables[t].get(h) {
                if COUNTED {
                    assert!(w.reg.cx().retain(e.obj));
                }
                w.maps.push(e.obj);
            }
        }
        Op::Unmap(i) => {
            if i < w.maps.len() {
                let o = w.maps.swap_remove(i);
                if COUNTED {
                    w.reg.cx().release(o);
                }
            }
        }
        Op::SockPair(t) => {
            // (and in table 0 the pair's reading end sent through its own ring: a socket queued in itself, which only a pass can free once the table lets go)
            if let Ok((x, y)) = socket_create_rights(&mut w.reg.cx(), &mut w.tables[t]) {
                if t == 0 {
                    let sent = socket_write_rights(&mut w.reg.cx(), &mut w.tables[t], x, y, b"ab");
                    assert_eq!(sent, Ok(2));
                    SENT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                }
            }
        }
        Op::SockSend { t, h, give } => {
            if socket_write_rights(&mut w.reg.cx(), &mut w.tables[t], h, give, b"ab").is_ok() {
                SENT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            }
        }
        Op::SockRecv { t, h, max, want } => {
            if want {
                let _ = socket_read_rights(&mut w.reg.cx(), &mut w.tables[t], h, max);
            } else {
                let _ = socket_read(&mut w.reg.cx(), &w.tables[t], h, max);
            }
        }
        Op::SockPeek { t, h } => sock_peek(w, t, h),
    }
    w.pay();
}

/// A peek with RIGHTS: the duplicate of the front record's handle, made in the caller's table (the caller's own, as the call does).
fn sock_peek(w: &mut World, t: usize, h: Handle) {
    let mut buf = [0u8; 8];
    let r = socket_peek_rights(
        &mut w.reg.cx(),
        &w.tables[t],
        h,
        (4, None),
        &mut buf,
        &mut |_: &[u8]| Ok(()),
    );
    if let Ok((_, Some(e))) = r {
        if e.rights.contains(abi::rights::Rights::DUPLICATE) {
            let _ = socket_dup_entry(&mut w.reg.cx(), &mut w.tables[t], e);
        }
    }
}

fn same_tables(a: &World, b: &World) {
    for t in 0..TABLES {
        let x: Vec<Handle> = a.tables[t].handle_values().collect();
        let y: Vec<Handle> = b.tables[t].handle_values().collect();
        assert_eq!(
            x, y,
            "the worlds' tables went apart (the model's own check)"
        );
    }
}

/// After every random operation: the counts are right in both worlds, and a whole in-flight pass frees exactly what a whole sweep frees.
#[test]
fn a_pass_frees_exactly_what_the_sweep_frees() {
    let seeds = if cfg!(miri) { 2 } else { 40 };
    let mut freed_total = 0;
    for seed in 1..=seeds {
        let mut rng = Rng::new(seed);
        let (mut a, mut b) = (World::new(), World::new());
        for step in 0..300 {
            let op = choose(&mut rng, &a);
            apply(&mut a, &op);
            apply(&mut b, &op);
            let what = format!("seed {seed} step {step} after {op:?}");
            a.audit(&what);
            b.audit(&what);
            same_tables(&a, &b);
            let budget = [1, 3, 64][(step % 3) as usize];
            let before = a.reg.cx().live();
            let fa = a.inflight_pass(budget);
            let fb = b.sweep();
            freed_total += before - a.reg.cx().live();
            a.audit(&what);
            b.audit(&what);
            a.safe(&what);
            assert_eq!(
                a.koids(),
                b.koids(),
                "{what}: the in-flight pass freed {fa}, the sweep {fb}: they left different objects"
            );
        }
    }
    assert!(
        freed_total > 500 || cfg!(miri),
        "the operations made little garbage ({freed_total} freed): the model means nothing"
    );
    assert!(
        SENT.load(std::sync::atomic::Ordering::Relaxed) > 40 || cfg!(miri),
        "the operations sent no handle through a socket: the model means nothing for rights"
    );
}

/// A pass a unit at a time with operations between its slices: nothing named is ever freed, A never frees what the sweep (after the same operations)
/// keeps, and a whole pass after it agrees with the sweep again.
#[test]
fn operations_between_a_passs_slices_lose_nothing() {
    let seeds = if cfg!(miri) { 2 } else { 60 };
    for seed in 1..=seeds {
        let mut rng = Rng::new(seed ^ 0xA5A5);
        let (mut a, mut b) = (World::new(), World::new());
        // (a graph to work on, with garbage in it)
        for _ in 0..60 {
            let op = choose(&mut rng, &a);
            apply(&mut a, &op);
            apply(&mut b, &op);
        }
        for round in 0..20 {
            assert!(a.reg.collecting(|cx| a.pass.begin(cx)));
            let mut slices = 0;
            loop {
                let what = format!("seed {seed} round {round} slice {slices}");
                if rng.below(2) == 0 {
                    let op = choose(&mut rng, &a);
                    if !op.is_socket() {
                        apply(&mut a, &op);
                        apply(&mut b, &op);
                        if !a.pass.freeing() {
                            a.audit(&what);
                        }
                    }
                }
                a.safe(&what);
                if let SweepStep::Done(_) = a.reg.collecting(|cx| a.pass.step(cx, 1)) {
                    break;
                }
                slices += 1;
                assert!(slices < 100_000);
            }
            a.pay();
            let what = format!("seed {seed} round {round}");
            a.safe(&what);
            a.audit(&what);
            b.sweep();
            let (ka, kb) = (a.koids(), b.koids());
            assert!(
                kb.is_subset(&ka),
                "{what}: the pass freed objects the sweep keeps: {:?}",
                kb.difference(&ka).collect::<Vec<_>>()
            );
            a.inflight_pass(4);
            assert_eq!(
                a.koids(),
                b.koids(),
                "{what}: the next whole pass disagrees"
            );
        }
    }
}

/// The ends of a pair made in `t`, and its objects.
fn pair(w: &mut World, t: usize) -> (Handle, Handle) {
    channel_create(&mut w.reg.cx(), &mut w.tables[t]).unwrap()
}

/// The take-out's barrier: `cb` sits in `qb`'s queue (a table holds `qb`) and `xa` in `cb`'s; the pass finds both all in flight, `cb` a root (its
/// reference from `qb`'s queue is not a candidate's) and `xa` reached only through `cb`. Before the flood follows `cb`, the reader takes `cb` out of
/// `qb` and `xa` out of `cb`: `xa` is in the reader's table, and the pass must not free it.
#[test]
fn a_handle_read_out_of_a_queue_during_a_pass_is_not_freed() {
    let mut w = World::new();
    let (qa, qb) = pair(&mut w, 0);
    let (ca, cb) = pair(&mut w, 0);
    let (xa, xb) = pair(&mut w, 0);
    channel_write_from(
        &mut w.reg.cx(),
        &mut w.tables[0],
        ca,
        b"",
        &[xa],
        &mut w.jobs,
        None,
    )
    .unwrap();
    channel_write_from(
        &mut w.reg.cx(),
        &mut w.tables[0],
        qa,
        b"",
        &[cb],
        &mut w.jobs,
        None,
    )
    .unwrap();
    w.tables[0].close(&mut w.reg.cx(), ca).unwrap();
    w.tables[0].close(&mut w.reg.cx(), xb).unwrap();
    assert!(w.reg.collecting(|cx| w.pass.begin(cx)));
    let mut n = 0;
    while !w.pass.flooding() {
        assert!(matches!(
            w.reg.collecting(|cx| w.pass.step(cx, 1)),
            SweepStep::More
        ));
        n += 1;
        assert!(n < 100);
    }
    assert!(w.pass.candidates() >= 2, "cb and xa are candidates");
    // the reader: cb out of qb, then xa out of cb
    let got = channel_read(&mut w.reg.cx(), &mut w.tables[1], qb, 64, 4);
    assert!(got.is_err(), "qb is table 0's");
    let got = channel_read(&mut w.reg.cx(), &mut w.tables[0], qb, 64, 4).unwrap();
    let cb2 = got.handles[0];
    let got = channel_read(&mut w.reg.cx(), &mut w.tables[0], cb2, 64, 4).unwrap();
    let xa2 = got.handles[0];
    while !matches!(
        w.reg.collecting(|cx| w.pass.step(cx, 1)),
        SweepStep::Done(_)
    ) {}
    w.pay();
    w.safe("the reader's handles after the pass");
    let x = w.tables[0].get(xa2).unwrap().obj;
    assert!(
        w.reg.cx().is_alive(x),
        "the pass freed the object the reader moved out of a queue"
    );
    w.audit("after the pass");
}

/// A mapping keeps its object with a counted reference of its own: a channel end that a mapping holds, put in a cycle's queue with every handle
/// closed, is not all in flight, and no pass frees it (the sweep, from the mapping as a root, keeps it too).
#[test]
fn a_mapped_object_in_a_cycle_is_kept() {
    let (mut a, mut b) = (World::new(), World::new());
    for w in [&mut a, &mut b] {
        let (pa, pb) = pair(w, 0);
        let (ra, rb) = pair(w, 0);
        // (the mapping holds rb; rb and pb hold each other through their queues, and every handle goes)
        let rb_obj = w.tables[0].get(rb).unwrap().obj;
        if COUNTED {
            assert!(w.reg.cx().retain(rb_obj));
        }
        w.maps.push(rb_obj);
        channel_write_from(
            &mut w.reg.cx(),
            &mut w.tables[0],
            pa,
            b"",
            &[rb],
            &mut w.jobs,
            None,
        )
        .unwrap();
        channel_write_from(
            &mut w.reg.cx(),
            &mut w.tables[0],
            ra,
            b"",
            &[pb],
            &mut w.jobs,
            None,
        )
        .unwrap();
        w.tables[0].close(&mut w.reg.cx(), pa).unwrap();
        w.tables[0].close(&mut w.reg.cx(), ra).unwrap();
    }
    a.inflight_pass(2);
    b.sweep();
    a.safe("a mapping's object after a pass");
    assert_eq!(
        a.koids(),
        b.koids(),
        "the pass and the sweep disagree about a mapped object"
    );
}

/// Step `w`'s pass until `at` says it is there (bounded).
fn step_until(w: &mut World, at: fn(&Pass) -> bool) {
    let mut n = 0;
    while !at(&w.pass) {
        assert!(matches!(
            w.reg.collecting(|cx| w.pass.step(cx, 1)),
            SweepStep::More
        ));
        n += 1;
        assert!(n < 1000, "the pass never got there");
    }
}

/// A weak link made strong between two slices of the freeing (IF1: the kernel puts a thread's or a process's own object in its table with a reference
/// of its own, `ksys::exception`, `ksys::proc`): the candidate is made live by the insert's barrier, the freeing skips it, the pass follows the stack
/// before it ends (nothing of it is left for the next pass), and the counts stay exact: what the doomed holders' queues held left the counts with them.
#[test]
fn a_candidate_made_strong_during_the_freeing_is_kept_and_counted() {
    let mut w = World::new();
    // (an event in a cycle's queues, with every handle gone: a candidate)
    let (pa, pb) = pair(&mut w, 0);
    let (ra, rb) = pair(&mut w, 0);
    let ev = event_create(&mut w.reg.cx(), &mut w.tables[0]).unwrap();
    let e = w.tables[0].get(ev).unwrap();
    let (t, rights) = (e.obj, e.rights);
    let holder = w.tables[0].get(pb).unwrap().obj;
    // (pb in flight first: the pass's freeing takes its cells in the order they first went into flight, so pb, the event's holder, goes first)
    channel_write_from(
        &mut w.reg.cx(),
        &mut w.tables[0],
        ra,
        b"",
        &[pb],
        &mut w.jobs,
        None,
    )
    .unwrap();
    channel_write_from(
        &mut w.reg.cx(),
        &mut w.tables[0],
        pa,
        b"",
        &[rb, ev],
        &mut w.jobs,
        None,
    )
    .unwrap();
    w.tables[0].close(&mut w.reg.cx(), pa).unwrap();
    w.tables[0].close(&mut w.reg.cx(), ra).unwrap();
    assert!(w.reg.collecting(|cx| w.pass.begin(cx)));
    step_until(&mut w, Pass::freeing);
    // (one slice of the freeing at a time until the event's holder is doomed and the event is not yet)
    let mut n = 0;
    while w.reg.cx().is_alive(holder) {
        assert!(matches!(
            w.reg.collecting(|cx| w.pass.step(cx, 1)),
            SweepStep::More
        ));
        n += 1;
        assert!(n < 100);
    }
    assert!(
        w.reg.cx().is_alive(t),
        "the test meant to make the event strong before its doom"
    );
    assert!(w.reg.cx().retain(t));
    let strong = w.tables[1].insert(&mut w.reg, t, rights).unwrap();
    while !matches!(
        w.reg.collecting(|cx| w.pass.step(cx, 1)),
        SweepStep::Done(_)
    ) {}
    w.pay();
    assert!(
        w.reg.cx().is_alive(t),
        "the pass freed an object a table holds"
    );
    w.audit("after the pass");
    assert_eq!(
        w.reg.cx().shared().infl(t),
        0,
        "the doomed queues' entries stayed counted"
    );
    // (the next pass ends, and leaves only the event)
    w.inflight_pass(1);
    assert_eq!(w.reg.cx().live(), 1);
    w.tables[1].close(&mut w.reg.cx(), strong).unwrap();
    w.pay();
    assert_eq!(w.reg.cx().live(), 0);
}

/// A candidate that dies by reference count while the pass runs, and whose slot a creation takes again before the freeing: the new object is never
/// doomed for the old candidate's mark (`place` gives the slot its born mark under the slot's lock).
#[test]
fn a_slot_used_again_during_a_pass_keeps_its_new_object() {
    let mut w = World::new();
    // (lb's queue holds y, y's holds x: both candidates while lb has a handle)
    let (la, lb) = pair(&mut w, 0);
    let (ya, yb) = pair(&mut w, 0);
    let (xa, xb) = pair(&mut w, 0);
    channel_write_from(
        &mut w.reg.cx(),
        &mut w.tables[0],
        ya,
        b"",
        &[xb],
        &mut w.jobs,
        None,
    )
    .unwrap();
    channel_write_from(
        &mut w.reg.cx(),
        &mut w.tables[0],
        la,
        b"",
        &[yb],
        &mut w.jobs,
        None,
    )
    .unwrap();
    for h in [ya, xa] {
        w.tables[0].close(&mut w.reg.cx(), h).unwrap();
    }
    assert!(w.reg.collecting(|cx| w.pass.begin(cx)));
    let mut n = 0;
    while w.pass.candidates() < 2 {
        assert!(matches!(
            w.reg.collecting(|cx| w.pass.step(cx, 1)),
            SweepStep::More
        ));
        n += 1;
        assert!(n < 100);
    }
    // (lb goes: y and x die by reference count, and their slots are made again)
    w.tables[0].close(&mut w.reg.cx(), lb).unwrap();
    w.tables[0].close(&mut w.reg.cx(), la).unwrap();
    w.pay();
    for _ in 0..8 {
        event_create(&mut w.reg.cx(), &mut w.tables[1]).unwrap();
    }
    while !matches!(
        w.reg.collecting(|cx| w.pass.step(cx, 1)),
        SweepStep::Done(_)
    ) {}
    w.pay();
    w.safe("the objects made during the pass");
    w.audit("after the pass");
    assert_eq!(w.reg.cx().live(), 8);
}

/// OQ2, SW1: a handle read out of a socket's ring during a pass is not freed. The record's object is a candidate (in flight, reachable only through the ring); the reader takes it
/// out of the ring into its table after the pass has traced the ring (the take-out lowered the count and shaded the object); the pass ends and the object is alive.
#[test]
fn a_handle_read_out_of_a_socket_during_a_pass_is_not_freed() {
    let mut w = World::new();
    let (sx, sy) = socket_create_rights(&mut w.reg.cx(), &mut w.tables[0]).unwrap();
    let (ea, eb) = pair(&mut w, 0);
    socket_write_rights(&mut w.reg.cx(), &mut w.tables[0], sx, ea, b"z").unwrap();
    w.audit("after the write");
    w.tables[0].close(&mut w.reg.cx(), eb).unwrap();
    assert!(w.reg.collecting(|cx| w.pass.begin(cx)));
    let mut n = 0;
    while !w.pass.flooding() {
        assert!(matches!(
            w.reg.collecting(|cx| w.pass.step(cx, 1)),
            SweepStep::More
        ));
        n += 1;
        assert!(n < 100);
    }
    assert!(
        w.pass.candidates() >= 1,
        "the record's object is a candidate"
    );
    // (the read's commit takes the record out of the ring; the pass ends before the reader's table has the handle: the take-out shaded the object, so the pass keeps it)
    let mut claim =
        socket_claim_rights(&mut w.reg.cx(), &w.tables[0], sy, (8, None), Some(true)).unwrap();
    assert_eq!(claim.n(), 1);
    let e = socket_commit_rights(&mut w.reg.cx(), &mut claim, &mut w.jobs)
        .unwrap()
        .expect("the record came with the read");
    while !matches!(
        w.reg.collecting(|cx| w.pass.step(cx, 1)),
        SweepStep::Done(_)
    ) {}
    w.pay();
    assert!(
        w.reg.cx().is_alive(e.obj),
        "the pass freed the object between the ring's take-out and the reader's table"
    );
    let h = w.tables[0]
        .insert(&mut w.reg.cx(), e.obj, e.rights)
        .unwrap();
    w.safe("the reader's handle after the pass");
    let o = w.tables[0].get(h).unwrap().obj;
    assert!(
        w.reg.cx().is_alive(o),
        "the pass freed the object the reader took out of a socket's ring"
    );
    w.audit("after the pass");
}

/// OQ2, IF1: a socket queued in itself (its reading end sent through its own ring), and two ends holding each other's far ends, are garbage once the tables let go: a pass frees them.
#[test]
fn a_socket_queued_in_itself_and_sockets_holding_each_other_are_freed() {
    let mut w = World::new();
    let before = w.reg.cx().live();
    let (x, y) = socket_create_rights(&mut w.reg.cx(), &mut w.tables[0]).unwrap();
    socket_write_rights(&mut w.reg.cx(), &mut w.tables[0], x, y, b"a").unwrap();
    let (p, q) = socket_create_rights(&mut w.reg.cx(), &mut w.tables[0]).unwrap();
    let (r, s) = socket_create_rights(&mut w.reg.cx(), &mut w.tables[0]).unwrap();
    socket_write_rights(&mut w.reg.cx(), &mut w.tables[0], p, s, b"a").unwrap();
    socket_write_rights(&mut w.reg.cx(), &mut w.tables[0], r, q, b"a").unwrap();
    w.audit("after the writes");
    for h in [x, p, r] {
        w.tables[0].close(&mut w.reg.cx(), h).unwrap();
    }
    assert!(w.reg.cx().live() > before);
    w.inflight_pass(64);
    w.audit("after the pass");
    assert_eq!(w.reg.cx().live(), before, "the cycles were not freed");
}

/// OQ2: self-queued sockets are the trigger's garbage: a few hundred of them, each alive only through its own ring, make the collector's trigger ask for a pass (the suite's
/// `a_socket_queued_in_itself_through_its_own_rights_is_collected` waits for exactly that), and the pass frees them.
#[test]
fn self_queued_sockets_make_the_trigger_ask_and_the_pass_frees_them() {
    let mut w = World::new();
    w.tables[0] = HandleTable::new(4096);
    let before = w.reg.cx().live();
    let mut rounds = 0;
    while !w.reg.cx().needs_sweep() {
        assert!(rounds < 560, "no ask after {rounds} rounds");
        let (x, y) = socket_create_rights(&mut w.reg.cx(), &mut w.tables[0]).unwrap();
        socket_write_rights(&mut w.reg.cx(), &mut w.tables[0], x, y, b"s").unwrap();
        w.tables[0].close(&mut w.reg.cx(), x).unwrap();
        rounds += 1;
    }
    assert!(w.reg.cx().live() > before);
    w.inflight_pass(64);
    assert_eq!(
        w.reg.cx().live(),
        before,
        "the pass left self-queued sockets"
    );
}
