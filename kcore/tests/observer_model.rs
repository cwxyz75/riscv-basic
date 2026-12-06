//! WOB1: the observer lists and the stored signal words against today's wait table (W-SPEC amendment of 2026-12-04, items 1, 2 and 5; OD277).
//!
//! Two registries run the same random sequence of operations (create, write, read, call, reply, close, replace, transfer, bind, unbind, rearm,
//! destroy, kill): the **reference** is today's design kept as test code (the registry's dirty log committed by `WaitTable`, then the ports brought up
//! to date from the touched bound objects), the other **observes** (`Registry::obs_enable`: a stored signal word per object, an observer list per
//! object, wakes returned as a value, no log read at all). After every step:
//!
//! * the threads the new code woke are a subset of the reference's, and every thread the reference woke and the new code did not (the reference
//!   wakes spuriously for a forced touch of another handle, and every waiter of a port when a handle to it goes) has a **false predicate**, waits
//!   through a handle that still exists, and is not a call whose reply came; they are put back to sleep in the reference, so the two keep the same
//!   threads asleep;
//! * every thread still asleep in the new world has a false predicate (W4; a port's poller behind the baton may have a true one);
//! * the ports' ready lists are equal, in order (PQ1), and each equals the scan of its bindings;
//! * every stored word equals what the object's state derives, the observer lists and the call map are consistent (`obs_audit`), and no wake found
//!   no room in the answer.
//!
//! The mutation checks (by hand, once each): a mutation that forgets a peer's word (`settle` of one end only) and a close that wakes nobody
//! (`obs_through` removed) must each fail it.

mod common;
use abi::rights::Rights;
use abi::signals;
use abi::Handle;
use common::{Rng, SEEDS, STEPS};
use kcore::handle::HandleTable;
use kcore::ipc::*;
use kcore::job::Jobs;
use kcore::object::ObjId;
use kcore::observe::{ObsKind, Via};
use kcore::pressure::Level;
use kcore::wait::WaitTable;
use std::collections::{BTreeMap, BTreeSet};

struct World {
    reg: Kobjs,
    tables: [HandleTable; 2],
}

impl World {
    fn new(observing: bool) -> World {
        let mut reg = Kobjs::new();
        if observing {
            reg.obs_enable().unwrap();
        }
        World {
            reg,
            tables: [HandleTable::new(64), HandleTable::new(64)],
        }
    }
}

#[derive(Clone, Debug)]
enum Op {
    Chan(usize),
    Sock(usize),
    Event(usize),
    Port(usize),
    Write(usize, Handle, Vec<u8>, Vec<Handle>),
    Read(usize, Handle),
    ReadTx(usize, Handle, u32),
    SockWrite(usize, Handle),
    SockRead(usize, Handle),
    Signal(usize, Handle, u32, u32),
    Shutdown(usize, Handle),
    Bind(usize, Handle, Handle, u32, u64, u64),
    Unbind(usize, Handle, u64),
    Rearm(usize, Handle, u64),
    Poll(usize, Handle),
    Queue(usize, Handle, u64),
    Close(usize, Handle),
    Replace(usize, Handle),
    Dup(usize, Handle),
    Drain(usize),
    Sweep,
    Proc(usize, u64),
    Thr(usize, u64),
    Press(usize),
    ProcTerm(usize, Handle),
    ProcStop(usize, Handle, bool),
    ThrSusp(usize, Handle, bool),
    ThrTerm(usize, Handle),
    Pressure(u8),
}

fn level(n: u8) -> Level {
    match n {
        0 => Level::Normal,
        1 => Level::Low,
        _ => Level::Critical,
    }
}

/// Apply `op` to a world; what it returned, as text (the two worlds must say the same).
fn apply(w: &mut World, op: &Op) -> String {
    let World { reg, tables } = w;
    match op {
        Op::Chan(t) => format!("{:?}", channel_create(reg, &mut tables[*t])),
        Op::Sock(t) => format!("{:?}", socket_create(reg, &mut tables[*t])),
        Op::Event(t) => format!("{:?}", event_create(reg, &mut tables[*t])),
        Op::Port(t) => format!("{:?}", port_create(reg, &mut tables[*t])),
        Op::Write(t, h, d, hs) => format!("{:?}", channel_write(reg, &mut tables[*t], *h, d, hs)),
        Op::Read(t, h) => format!(
            "{:?}",
            channel_read(reg, &mut tables[*t], *h, 64, 4).map(|r| (r.data, r.handles.len()))
        ),
        Op::ReadTx(t, h, x) => format!(
            "{:?}",
            channel_read_txid(reg, &mut tables[*t], *h, *x, 64, 4)
                .map(|r| (r.data, r.handles.len()))
        ),
        Op::SockWrite(t, h) => format!("{:?}", socket_write(reg, &tables[*t], *h, &[1u8; 200])),
        Op::SockRead(t, h) => format!("{:?}", socket_read(reg, &tables[*t], *h, 100)),
        Op::Signal(t, h, clear, set) => {
            format!("{:?}", event_signal(reg, &tables[*t], *h, *clear, *set))
        }
        Op::Shutdown(t, h) => format!("{:?}", socket_shutdown(reg, &tables[*t], *h)),
        Op::Bind(t, p, o, mask, key, flags) => format!(
            "{:?}",
            port_bind_flags_in(
                reg,
                &tables[*t],
                *p,
                *o,
                u64::from(*mask),
                *key,
                *flags,
                &mut Jobs::new()
            )
        ),
        Op::Unbind(t, p, k) => format!("{:?}", port_unbind(reg, &tables[*t], *p, *k)),
        Op::Rearm(t, p, k) => format!(
            "{:?}",
            port_rearm_in(reg, &tables[*t], *p, *k, &mut Jobs::new())
        ),
        Op::Poll(t, p) => format!("{:?}", port_poll(reg, &tables[*t], *p)),
        Op::Queue(t, p, k) => format!("{:?}", port_queue(reg, &tables[*t], *p, *k, [7; 32])),
        Op::Close(t, h) => format!("{:?}", tables[*t].close(reg, *h)),
        Op::Replace(t, h) => format!("{:?}", tables[*t].replace(reg, *h, Rights::SAME)),
        Op::Dup(t, h) => format!("{:?}", tables[*t].duplicate(reg, *h, Rights::SAME)),
        Op::Drain(t) => {
            tables[*t].drain(reg);
            String::new()
        }
        Op::Proc(t, pid) => format!(
            "{:?}",
            process_object_create(reg, &mut tables[*t], *pid, false).map(|r| r.0)
        ),
        Op::Thr(t, pid) => format!(
            "{:?}",
            thread_object_create(reg, &mut tables[*t], *pid).map(|r| r.0)
        ),
        Op::Press(t) => format!(
            "{:?}",
            pressure_object_create_in(
                reg,
                &mut tables[*t],
                Level::Normal,
                &mut Quota::uncharged(&mut Jobs::new())
            )
        ),
        Op::ProcTerm(t, h) => {
            if let Ok(e) = tables[*t].get(*h) {
                process_mark_terminated(reg, e.obj, 3);
            }
            String::new()
        }
        Op::ProcStop(t, h, b) => {
            if let Ok(e) = tables[*t].get(*h) {
                process_set_stopped(reg, e.obj, *b);
            }
            String::new()
        }
        Op::ThrSusp(t, h, b) => {
            if let Ok(e) = tables[*t].get(*h) {
                thread_set_suspended(reg, e.obj, *b);
            }
            String::new()
        }
        Op::ThrTerm(t, h) => {
            if let Ok(e) = tables[*t].get(*h) {
                thread_mark_terminated(reg, e.obj, 1);
            }
            String::new()
        }
        Op::Pressure(l) => {
            sync_pressure_signals(reg, level(*l));
            String::new()
        }
        Op::Sweep => {
            let roots: Vec<ObjId> = tables.iter().flat_map(|t| t.objects()).collect();
            reg.sweep(&roots);
            String::new()
        }
    }
}

fn pick(rng: &mut Rng, t: &HandleTable) -> Option<Handle> {
    let hs: Vec<_> = (1..=8191u64)
        .map(Handle)
        .filter(|h| t.get(*h).is_ok())
        .take(64)
        .collect();
    if hs.is_empty() {
        None
    } else {
        Some(hs[rng.below(hs.len() as u64) as usize])
    }
}

/// What a blocked thread waits for, as the model knows it (the same in both worlds).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Waiting {
    table: usize,
    handle: Handle,
    obj: ObjId,
    kind: Kind,
    /// Waits with no handle (`Via::NONE`): no handle removal reaches it.
    none: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Kind {
    Mask(u32),
    Poller(u32),
    Call(u32),
}

/// The `Via` of a wait in the new world.
fn via_of(nw: &World, w: &Waiting) -> Via {
    if w.none {
        Via::NONE
    } else {
        Via {
            table: nw.tables[w.table].id(),
            handle: w.handle.0,
        }
    }
}

fn predicate(reg: &Kobjs, w: &Waiting) -> bool {
    let Some(s) = signals_of_object(reg, w.obj) else {
        return true; // (a dead object: the waiter must learn it)
    };
    match w.kind {
        Kind::Mask(m) | Kind::Poller(m) => s & m != 0,
        Kind::Call(x) => s & signals::PEER_CLOSED != 0 || channel_has_txid(reg, w.obj, x),
    }
}

#[derive(Default, Debug)]
struct Cov {
    both: usize,
    ref_only: usize,
    call_wakes: usize,
    poller_wakes: usize,
    port_lists_nonempty: usize,
    none_wakes: usize,
    dup_calls: usize,
    other_kinds: usize,
}

fn run(seed: u64, cov: &mut Cov) {
    let mut rng = Rng::new(seed);
    let mut rf = World::new(false);
    let mut nw = World::new(true);
    let mut waits = WaitTable::new();
    let mut jobs = Jobs::new();
    let mut njobs = Jobs::new();
    let mut blocked: BTreeMap<u64, Waiting> = BTreeMap::new();
    // the threads that have been woken and have yet to poll (a woken poller polls: the baton passes at the next commit)
    let mut polls: Vec<ObjId> = Vec::new();
    let mut pairs: Vec<(usize, Handle, Handle)> = Vec::new();
    let mut calls: Vec<(usize, Handle, Handle, u32)> = Vec::new(); // (table, the caller's end, the server's end, txid)
                                                                   // each port's ready list at the end of the last step: a port whose list changed is named in the answer
    let mut lists: BTreeMap<ObjId, Vec<(bool, u64)>> = BTreeMap::new();
    for step in 0..STEPS {
        let ti = rng.below(2) as usize;
        let ctx = |what: &str| format!("seed {seed} step {step} {what}");
        // --- the operation
        let mut call_started: Option<(u64, Waiting)> = None;
        let op: Option<Op> = match rng.below(32) {
            0 => Some(Op::Chan(ti)),
            1 => Some(Op::Sock(ti)),
            2 => Some(Op::Event(ti)),
            3 => Some(Op::Port(ti)),
            4 | 5 => pick(&mut rng, &rf.tables[ti]).map(|h| {
                let carry = pick(&mut rng, &rf.tables[ti]).filter(|c| *c != h && rng.chance(30));
                Op::Write(ti, h, b"m".to_vec(), carry.into_iter().collect())
            }),
            6 => pick(&mut rng, &rf.tables[ti]).map(|h| Op::Read(ti, h)),
            7 => pick(&mut rng, &rf.tables[ti]).map(|h| Op::SockWrite(ti, h)),
            8 => pick(&mut rng, &rf.tables[ti]).map(|h| Op::SockRead(ti, h)),
            9 => pick(&mut rng, &rf.tables[ti]).map(|h| {
                let bit = 1 << (24 + rng.below(4));
                let (clear, set) = if rng.chance(50) { (bit, 0) } else { (0, bit) };
                Op::Signal(ti, h, clear, set)
            }),
            10 => match (
                pick(&mut rng, &rf.tables[ti]),
                pick(&mut rng, &rf.tables[ti]),
            ) {
                (Some(p), Some(o)) => {
                    let masks = [
                        signals::READABLE,
                        signals::PEER_CLOSED,
                        signals::WRITABLE,
                        1 << 24,
                        1 << 25,
                        signals::TERMINATED,
                        signals::PRESSURE_LOW,
                    ];
                    let flags = if rng.chance(25) {
                        abi::port_flags::ONESHOT
                    } else {
                        0
                    };
                    Some(Op::Bind(
                        ti,
                        p,
                        o,
                        masks[rng.below(7) as usize],
                        rng.below(6),
                        flags,
                    ))
                }
                _ => None,
            },
            11 => pick(&mut rng, &rf.tables[ti]).map(|h| Op::Close(ti, h)),
            12 => pick(&mut rng, &rf.tables[ti]).map(|h| Op::Replace(ti, h)),
            13 => pick(&mut rng, &rf.tables[ti]).map(|p| Op::Unbind(ti, p, rng.below(6))),
            14 => pick(&mut rng, &rf.tables[ti]).map(|p| Op::Poll(ti, p)),
            15 => pick(&mut rng, &rf.tables[ti]).map(|p| Op::Rearm(ti, p, rng.below(6))),
            16 => pick(&mut rng, &rf.tables[ti]).map(|p| Op::Queue(ti, p, rng.below(6))),
            17 => pick(&mut rng, &rf.tables[ti]).map(|h| Op::Shutdown(ti, h)),
            18 | 29 | 30 => {
                // a call: a thread writes a request numbered `txid` on one end of a pair and waits for the reply on that end
                let free: Vec<u64> = (1..=6u64).filter(|t| !blocked.contains_key(t)).collect();
                if pairs.is_empty() || free.is_empty() {
                    None
                } else {
                    let (pt, a, b) = pairs[rng.below(pairs.len() as u64) as usize];
                    let (mine, theirs) = if rng.chance(50) { (a, b) } else { (b, a) };
                    let t = free[rng.below(free.len() as u64) as usize];
                    let txid = 1 + rng.below(2) as u32;
                    // (the reply of an earlier call with this number, unread, would end the wait at once: the kernel does not block then)
                    let fresh = rf.tables[pt]
                        .get(mine)
                        .is_ok_and(|e| !channel_has_txid(&rf.reg, e.obj, txid));
                    if !fresh {
                        None
                    } else if let Ok(e) = rf.tables[pt].get(mine) {
                        let w = Waiting {
                            table: pt,
                            handle: mine,
                            obj: e.obj,
                            kind: Kind::Call(txid),
                            none: false,
                        };
                        call_started = Some((t, w));
                        calls.push((pt, mine, theirs, txid));
                        let mut d = txid.to_le_bytes().to_vec();
                        d.push(b'q');
                        Some(Op::Write(pt, mine, d, vec![]))
                    } else {
                        None
                    }
                }
            }
            19 | 20 => {
                // a reply to a call (or a read of one by its number)
                if calls.is_empty() {
                    None
                } else {
                    let (ct, mine, theirs, txid) = calls[rng.below(calls.len() as u64) as usize];
                    if rng.chance(70) {
                        let mut d = txid.to_le_bytes().to_vec();
                        d.push(b'r');
                        Some(Op::Write(ct, theirs, d, vec![]))
                    } else {
                        Some(Op::ReadTx(ct, mine, txid))
                    }
                }
            }
            21 => Some(if rng.chance(50) {
                Op::Drain(ti)
            } else {
                Op::Sweep
            }),
            22 | 23 => pick(&mut rng, &rf.tables[ti]).map(|h| Op::Dup(ti, h)),
            24 => Some(Op::Proc(ti, 1 + rng.below(4))),
            25 => Some(Op::Thr(ti, 1 + rng.below(4))),
            26 => Some(Op::Press(ti)),
            27 => pick(&mut rng, &rf.tables[ti]).map(|h| match rng.below(4) {
                0 => Op::ProcTerm(ti, h),
                1 => Op::ProcStop(ti, h, rng.chance(50)),
                2 => Op::ThrSusp(ti, h, rng.chance(50)),
                _ => Op::ThrTerm(ti, h),
            }),
            28 => Some(Op::Pressure(rng.below(3) as u8)),
            _ => None,
        };
        let mut said = (String::new(), String::new());
        if let Some(op) = &op {
            said = (apply(&mut rf, op), apply(&mut nw, op));
            assert_eq!(
                said.0,
                said.1,
                "{}",
                ctx(&format!("{op:?}: the worlds differ"))
            );
            if let Op::Chan(_) | Op::Sock(_) = op {
                if let (Op::Chan(t), true) = (op, said.0.starts_with("Ok((")) {
                    // "Ok((Handle(a), Handle(b)))"
                    let nums: Vec<u64> = said
                        .0
                        .split(|c: char| !c.is_ascii_digit())
                        .filter(|s| !s.is_empty())
                        .filter_map(|s| s.parse().ok())
                        .collect();
                    if nums.len() == 2 {
                        pairs.push((*t, Handle(nums[0]), Handle(nums[1])));
                    }
                }
            }
        }
        // the call's thread starts to wait (the write went)
        if let Some((t, w)) = call_started {
            if said.0.starts_with("Ok") {
                let Kind::Call(x) = w.kind else {
                    unreachable!()
                };
                waits.admit(t).unwrap();
                waits.register_call(t, w.obj, x);
                nw.reg.obs_admit(t).unwrap();
                if nw.reg.obs_call_waits(w.obj, x) {
                    cov.dup_calls += 1;
                }
                assert!(nw
                    .reg
                    .obs_register(t, w.obj, ObsKind::Call(x), via_of(&nw, &w))
                    .unwrap());
                blocked.insert(t, w);
            }
        }
        // --- the reference's commit (the kernel's: bindings of a removed handle end, the ports follow the touched objects, the table decides)
        for obj in polls.drain(..) {
            rf.reg.touch(obj); // (the woken poller's poll, noted)
            nw.reg.settle_port(obj);
        }
        let gone = rf.reg.take_gone();
        end_bindings_made_through(&mut rf.reg, &mut jobs, &gone);
        sync_ports(&mut rf.reg);
        let dirty = rf.reg.take_dirty();
        let forced: BTreeSet<ObjId> = dirty
            .items
            .iter()
            .filter(|(_, f)| *f)
            .map(|(i, _)| *i)
            .collect();
        let woken_ref: BTreeSet<u64> = {
            let reg = &rf.reg;
            waits
                .commit(
                    |id| signals_of_object(reg, id),
                    |id, f| reg.for_each_binder(id, f),
                    |ch, txid| channel_has_txid(reg, ch, txid),
                    dirty,
                )
                .iter()
                .copied()
                .collect()
        };
        // --- the new world: the same ends of bindings (the kernel's commit does it for the handles a section removed), then the answer
        let gone = nw.reg.take_gone();
        end_bindings_made_through(&mut nw.reg, &mut njobs, &gone);
        let note = nw.reg.take_notify();
        let woken_new: BTreeSet<u64> = note.threads.iter().copied().collect();
        assert_eq!(
            note.threads.len(),
            woken_new.len(),
            "{}",
            ctx("a thread named twice in one answer")
        );
        let ports_named: BTreeSet<ObjId> = note.ports.iter().copied().collect();
        nw.reg.recycle_notify(note);
        assert_eq!(nw.reg.obs_lost(), 0, "{}", ctx("a wake found no room"));

        // --- the comparison
        assert!(
            woken_new.is_subset(&woken_ref),
            "{}",
            ctx(&format!(
                "{op:?}: the new code woke {:?} the reference did not ({:?}; polls {polls:?})",
                woken_new.difference(&woken_ref).collect::<Vec<_>>(),
                woken_new
                    .difference(&woken_ref)
                    .map(|t| (blocked.get(t), signals_of_object(&rf.reg, blocked[t].obj)))
                    .collect::<Vec<_>>()
            ))
        );
        for t in &woken_ref {
            let w = blocked.get(t).copied().expect("a woken thread was blocked");
            if woken_new.contains(t) {
                // (it ran: its record is free)
                cov.both += 1;
                match w.kind {
                    Kind::Call(_) => cov.call_wakes += 1,
                    Kind::Poller(_) => cov.poller_wakes += 1,
                    Kind::Mask(_) => {}
                }
                if w.none {
                    cov.none_wakes += 1;
                }
                continue;
            }
            cov.ref_only += 1;
            // the reference woke it and the new code did not: it must be a spurious wake
            let removed = !w.none && rf.tables[w.table].get(w.handle).is_err();
            assert!(
                !removed,
                "{}",
                ctx(&format!(
                    "{op:?}: thread {t} waits through {:?}, which was removed, and was not woken",
                    w.handle
                ))
            );
            let poller_behind = matches!(w.kind, Kind::Poller(_)) && forced.contains(&w.obj);
            assert!(
                !predicate(&rf.reg, &w) || poller_behind,
                "{}",
                ctx(&format!(
                    "{op:?}: thread {t} ({w:?}) has a true predicate and was not woken"
                ))
            );
            // it goes back to sleep (it looked again and found nothing)
            waits.admit(*t).unwrap();
            match w.kind {
                Kind::Mask(m) => {
                    if matches!(rf.reg.get(w.obj), Some(KObj::Port(_))) {
                        waits.register_port(*t, w.obj, m)
                    } else {
                        waits.register(*t, w.obj, m)
                    }
                }
                Kind::Poller(m) => waits.register_poller(*t, w.obj, m),
                Kind::Call(x) => waits.register_call(*t, w.obj, x),
            }
            // (and in the new world, so that the two keep one arrival order)
            let okind = match w.kind {
                Kind::Mask(m) => ObsKind::Mask(m),
                Kind::Poller(m) => ObsKind::Poller(m),
                Kind::Call(x) => ObsKind::Call(x),
            };
            assert!(nw
                .reg
                .obs_register(*t, w.obj, okind, via_of(&nw, &w))
                .unwrap());
        }
        for t in &woken_new {
            if let Some(w) = blocked.remove(t) {
                // a woken poller polls: the port is noted again at the next commit, in both worlds (the baton, L21b)
                if matches!(w.kind, Kind::Poller(_))
                    && rf.reg.is_alive(w.obj)
                    && !forced.contains(&w.obj)
                {
                    polls.push(w.obj);
                }
            }
            assert!(nw.reg.obs_registration(*t).is_none());
        }
        // W4 of the new world
        for (t, w) in &blocked {
            assert!(
                nw.reg.obs_registration(*t).is_some(),
                "{}",
                ctx(&format!(
                    "thread {t} is blocked in the model and in no list"
                ))
            );
            let p = predicate(&nw.reg, w);
            let behind_baton = matches!(w.kind, Kind::Poller(_));
            assert!(
                !p || behind_baton,
                "{}",
                ctx(&format!(
                    "{op:?}: thread {t} ({w:?}) sleeps with a true predicate"
                ))
            );
        }
        // --- the ports and the words
        for id in rf.reg.live_ids().iter().copied() {
            if matches!(rf.reg.get(id), Some(KObj::Port(_))) {
                assert_eq!(
                    port_ready_list(&rf.reg, id),
                    port_ready_list(&nw.reg, id),
                    "{}",
                    ctx(&format!("{op:?}: the ready list of {id:?} differs"))
                );
                if !port_ready_list(&nw.reg, id).is_empty() {
                    cov.port_lists_nonempty += 1;
                }
                let now = port_ready_list(&nw.reg, id);
                if lists.get(&id).map_or(!now.is_empty(), |l| *l != now) {
                    assert!(
                        ports_named.contains(&id),
                        "{}",
                        ctx(&format!(
                            "{op:?}: the list of {id:?} changed and the answer does not name it"
                        ))
                    );
                }
                lists.insert(id, now);
                let listed: BTreeSet<u64> = port_ready_list(&nw.reg, id)
                    .into_iter()
                    .filter(|(p, _)| !p)
                    .map(|(_, k)| k)
                    .collect();
                let scan: BTreeSet<u64> = port_scan_ready(&nw.reg, id).into_iter().collect();
                assert_eq!(
                    listed,
                    scan,
                    "{}",
                    ctx("the list is not the scan of the bindings")
                );
            }
        }
        assert_eq!(rf.reg.live_ids().len(), nw.reg.live_ids().len());
        nw.reg
            .obs_audit()
            .unwrap_or_else(|e| panic!("{}", ctx(&format!("{op:?}: audit: {e}"))));
        // a reply the map holds is still queued (its entry goes when it is read, or with its end)
        for (pt, mine, _, txid) in &calls {
            if let Ok(e) = nw.tables[*pt].get(*mine) {
                if nw.reg.obs_call_serial(e.obj, *txid).is_some() {
                    assert!(
                        channel_has_txid(&nw.reg, e.obj, *txid),
                        "{}",
                        ctx(&format!("a call entry of {txid} outlives its reply"))
                    );
                }
            }
        }
        waits
            .audit(|o| rf.reg.get(o).is_some())
            .unwrap_or_else(|e| panic!("{}", ctx(&format!("wait table audit: {e}"))));
        // --- some threads start to wait (only when their predicate is false, as the kernel does); some give up
        for t in 1..=6u64 {
            if !blocked.contains_key(&t) && rng.chance(30) {
                let Some(h) = pick(&mut rng, &rf.tables[ti]) else {
                    continue;
                };
                let obj = rf.tables[ti].get(h).unwrap().obj;
                let is_port = matches!(rf.reg.get(obj), Some(KObj::Port(_)));
                let kind = if is_port && rng.chance(60) {
                    Kind::Poller(signals::READABLE)
                } else if is_port {
                    Kind::Mask(signals::READABLE)
                } else {
                    Kind::Mask(
                        [
                            signals::READABLE,
                            signals::WRITABLE,
                            signals::PEER_CLOSED,
                            1 << 24,
                            1 << 25,
                            signals::TERMINATED,
                            signals::SUSPENDED,
                            signals::PRESSURE_LOW,
                            signals::PRESSURE_CRITICAL,
                        ][rng.below(9) as usize],
                    )
                };
                let w = Waiting {
                    table: ti,
                    handle: h,
                    obj,
                    kind,
                    none: rng.chance(20),
                };
                if predicate(&rf.reg, &w) {
                    continue; // (the predicate holds: it does not block)
                }
                waits.admit(t).unwrap();
                nw.reg.obs_admit(t).unwrap();
                let okind = match kind {
                    Kind::Mask(m) => ObsKind::Mask(m),
                    Kind::Poller(m) => ObsKind::Poller(m),
                    Kind::Call(_) => unreachable!(),
                };
                match kind {
                    Kind::Mask(m) if is_port => waits.register_port(t, obj, m),
                    Kind::Mask(m) => waits.register(t, obj, m),
                    Kind::Poller(m) => waits.register_poller(t, obj, m),
                    Kind::Call(_) => unreachable!(),
                }
                assert!(nw.reg.obs_register(t, obj, okind, via_of(&nw, &w)).unwrap());
                if !matches!(kind, Kind::Mask(m) if m == signals::READABLE || m == signals::WRITABLE || m == signals::PEER_CLOSED || m & (3 << 24) != 0)
                {
                    cov.other_kinds += 1;
                }
                blocked.insert(t, w);
            }
        }
        // a thread may give up (a timeout or a kill)
        if rng.chance(10) {
            if let Some((&t, _)) = blocked.iter().next() {
                assert!(waits.forget(t));
                assert!(nw.reg.obs_forget(t));
                blocked.remove(&t);
            }
        }
    }
    // the end: the ports' objects are closed and everything is quiet
    let _ = (&mut calls, &mut pairs);
}

#[test]
fn observers_wake_what_the_wait_table_wakes_and_keep_the_ports_in_order() {
    let mut cov = Cov::default();
    for seed in 1..=SEEDS {
        run(seed, &mut cov);
    }
    eprintln!("{cov:?}");
    // (the walk reaches what it claims to check)
    assert!(
        cov.both > 50 && cov.call_wakes > 5 && cov.poller_wakes > 5,
        "{cov:?}"
    );
    assert!(cov.ref_only > 0 && cov.port_lists_nonempty > 100, "{cov:?}");
    assert!(
        cov.none_wakes > 3 && cov.dup_calls > 20 && cov.other_kinds > 3,
        "{cov:?}"
    );
}
