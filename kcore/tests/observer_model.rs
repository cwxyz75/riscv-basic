//! WOB1/WOB2: the observer lists and the stored signal words against a predicate oracle (W-SPEC amendment of 2026-12-04, items 1, 2 and 5; OD277).
//!
//! One registry (`Registry::obs_enable`: a stored signal word per object, an observer list per object, wakes returned as a value) runs a random
//! sequence of operations (create, write, read, call, reply, close, replace, transfer, bind, unbind, rearm, destroy, kill) with threads that block on
//! objects the way the kernel's waits do (check the predicate, register). The oracle is the predicate itself, computed from the objects' state. After
//! every step:
//!
//! * every thread woken has a **true predicate**, or waits through a handle that was removed (a close ends the wait); nobody is woken with a false one;
//! * every thread still asleep has a false predicate (W4: no lost wake; a port's poller behind the baton may have a true one);
//! * the ports' ready lists each equal the scan of their bindings, and a port whose list changed is named in the answer;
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
use kcore::observe::{Answer, CallStart, ObsKind, Via, View};
use kcore::pressure::Level;
use std::collections::{BTreeMap, BTreeSet};

struct World {
    reg: kcore::ipc::KOwned,
    tables: [HandleTable; 2],
    /// The world's ledger: the pressure objects are listed in its job tree (ORG2).
    jobs: Jobs,
}

impl World {
    fn new(observing: bool) -> World {
        let mut reg = kcore::ipc::KOwned {
            reg: kcore::object::Registry::new(),
            sec: kcore::observe::Section::new(),
            col: kcore::collect::Collector::new(),
        };
        if observing {
            reg.cx().obs_enable().unwrap();
        }
        World {
            reg,
            tables: [HandleTable::new(64), HandleTable::new(64)],
            jobs: Jobs::new(),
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
    /// A call's request by thread `.2` (call number `.3`) on end `.1`: queued, the call's record made and its wait registered in the one take.
    Call(usize, Handle, u64, u64),
    /// The server end `.1` reads (at most eight) messages up to the request of call `.2`, then answers it by its id.
    Reply(usize, Handle, u64),
    SockWrite(usize, Handle),
    SockRead(usize, Handle),
    Signal(usize, Handle, u32, u32),
    /// `socket_shutdown` with `how` (SC3: WRITE, READ or BOTH, and sometimes a `how` that is refused).
    Shutdown(usize, Handle, u64),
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
    let World { reg, tables, jobs } = w;
    match op {
        Op::Chan(t) => format!("{:?}", channel_create(&mut reg.cx(), &mut tables[*t])),
        Op::Sock(t) => format!("{:?}", socket_create(&mut reg.cx(), &mut tables[*t])),
        Op::Event(t) => format!("{:?}", event_create(&mut reg.cx(), &mut tables[*t])),
        Op::Port(t) => format!("{:?}", port_create(&mut reg.cx(), &mut tables[*t])),
        Op::Write(t, h, d, hs) => format!(
            "{:?}",
            channel_write(&mut reg.cx(), &mut tables[*t], *h, d, hs)
        ),
        Op::Read(t, h) => format!(
            "{:?}",
            channel_read(&mut reg.cx(), &mut tables[*t], *h, 64, 4)
                .map(|r| (r.data, r.handles.len()))
        ),
        Op::Call(t, h, tid, call_no) => {
            let rec = reg.cx().obs_rec_of(*tid);
            let via = Via {
                table: tables[*t].id(),
                handle: h.0,
            };
            let start = CallStart {
                tid: *tid,
                call_no: *call_no,
                rec,
                via,
            };
            format!(
                "{:?}",
                channel_write_from(
                    &mut reg.cx(),
                    &mut tables[*t],
                    *h,
                    b"q",
                    &[],
                    &mut Jobs::new(),
                    Some(start)
                )
            )
        }
        Op::Reply(t, h, id) => {
            for _ in 0..8 {
                match channel_read(&mut reg.cx(), &mut tables[*t], *h, 64, 4) {
                    Ok(r) if r.lent.is_some_and(|c| c.id == *id) => break,
                    Ok(_) => {}
                    Err(_) => break,
                }
            }
            format!(
                "{:?}",
                channel_reply_in(
                    &mut reg.cx(),
                    &mut tables[*t],
                    *h,
                    *id,
                    b"r",
                    &[],
                    &mut Jobs::new(),
                    &mut |_, _| {}
                )
            )
        }
        Op::SockWrite(t, h) => format!(
            "{:?}",
            socket_write(&mut reg.cx(), &tables[*t], *h, &[1u8; 200])
        ),
        Op::SockRead(t, h) => format!("{:?}", socket_read(&mut reg.cx(), &tables[*t], *h, 100)),
        Op::Signal(t, h, clear, set) => {
            format!(
                "{:?}",
                object_signal(&mut reg.cx(), &tables[*t], *h, *clear, *set)
            )
        }
        Op::Shutdown(t, h, how) => format!(
            "{:?}",
            socket_shutdown(&mut reg.cx(), &tables[*t], *h, *how)
        ),
        Op::Bind(t, p, o, mask, key, flags) => format!(
            "{:?}",
            port_bind_flags_in(
                &mut reg.cx(),
                &tables[*t],
                *p,
                *o,
                u64::from(*mask),
                *key,
                *flags,
                &mut Jobs::new()
            )
        ),
        Op::Unbind(t, p, k) => format!("{:?}", port_unbind(&mut reg.cx(), &tables[*t], *p, *k)),
        Op::Rearm(t, p, k) => format!(
            "{:?}",
            port_rearm_in(&mut reg.cx(), &tables[*t], *p, *k, &mut Jobs::new())
        ),
        Op::Poll(t, p) => format!("{:?}", port_poll(&mut reg.cx(), &tables[*t], *p)),
        Op::Queue(t, p, k) => format!(
            "{:?}",
            port_queue(&mut reg.cx(), &tables[*t], *p, *k, [7; 32])
        ),
        Op::Close(t, h) => format!("{:?}", tables[*t].close(&mut reg.cx(), *h)),
        Op::Replace(t, h) => format!("{:?}", tables[*t].replace(&mut reg.cx(), *h, Rights::SAME)),
        Op::Dup(t, h) => format!(
            "{:?}",
            tables[*t].duplicate(&mut reg.cx(), *h, Rights::SAME)
        ),
        Op::Drain(t) => {
            tables[*t].drain(&mut reg.cx());
            String::new()
        }
        Op::Proc(t, pid) => format!(
            "{:?}",
            process_object_create(&mut reg.cx(), &mut tables[*t], *pid, false).map(|r| r.0)
        ),
        Op::Thr(t, pid) => format!(
            "{:?}",
            thread_object_create(&mut reg.cx(), &mut tables[*t], *pid).map(|r| r.0)
        ),
        Op::Press(t) => format!(
            "{:?}",
            pressure_object_create_in(
                &mut reg.cx(),
                &mut tables[*t],
                Level::Normal,
                &mut Quota::uncharged(jobs)
            )
        ),
        Op::ProcTerm(t, h) => {
            if let Ok(e) = tables[*t].get(*h) {
                process_mark_terminated(&mut reg.cx(), e.obj, 3);
            }
            String::new()
        }
        Op::ProcStop(t, h, b) => {
            if let Ok(e) = tables[*t].get(*h) {
                process_set_stopped(&mut reg.cx(), e.obj, *b, &|| ());
            }
            String::new()
        }
        Op::ThrSusp(t, h, b) => {
            if let Ok(e) = tables[*t].get(*h) {
                thread_set_stop(
                    &mut reg.cx(),
                    e.obj,
                    kcore::suspend::Words {
                        suspended: *b,
                        at_user: false,
                    },
                );
            }
            String::new()
        }
        Op::ThrTerm(t, h) => {
            if let Ok(e) = tables[*t].get(*h) {
                thread_mark_terminated(&mut reg.cx(), e.obj, 1);
            }
            String::new()
        }
        Op::Pressure(l) => {
            sync_pressure_signals(&mut reg.cx(), jobs, level(*l));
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
    Call(u64),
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

/// Is a reply staged in call `id`'s record on `obj`?
fn call_replied(reg: &kcore::object::Registry<kcore::ipc::KObj>, obj: ObjId, id: u64) -> bool {
    reg.obs_call_replied(obj, id)
}

fn predicate(reg: &kcore::object::Registry<kcore::ipc::KObj>, w: &Waiting) -> bool {
    let Some(s) = signals_of_object(reg, w.obj) else {
        return true; // (a dead object: the waiter must learn it)
    };
    match w.kind {
        Kind::Mask(m) | Kind::Poller(m) => s & m != 0,
        Kind::Call(id) => s & signals::PEER_CLOSED != 0 || call_replied(reg, w.obj, id),
    }
}

#[derive(Default, Debug)]
struct Cov {
    both: usize,
    call_wakes: usize,
    poller_wakes: usize,
    port_lists_nonempty: usize,
    none_wakes: usize,
    dup_calls: usize,
    other_kinds: usize,
    edge_reports: usize,
    edge_coalesced: usize,
    edge_reasserted: usize,
    latched: usize,
    latched_outlived: usize,
}

fn run(seed: u64, cov: &mut Cov) {
    let mut rng = Rng::new(seed);
    let mut nw = World::new(true);
    let mut njobs = Jobs::new();
    let mut blocked: BTreeMap<u64, Waiting> = BTreeMap::new();
    // the pollers that have been woken and have yet to poll (a woken poller polls, at the next commit: it uses or gives back the port's grant)
    let mut polls: Vec<(u64, ObjId)> = Vec::new();
    // (OLF5) the threads a match woke and that have not run yet: the word each was matched with, which nothing that happens later may change
    let mut matched: BTreeMap<u64, u32> = BTreeMap::new();
    let mut pairs: Vec<(usize, Handle, Handle)> = Vec::new();
    let mut calls: Vec<(usize, Handle, Handle, u64)> = Vec::new(); // (table, the caller's end, the server's end, reply id)
                                                                   // each port's ready list at the end of the last step: a port whose list changed is named in the answer
    let mut lists: BTreeMap<ObjId, Vec<(bool, u64)>> = BTreeMap::new();
    for step in 0..STEPS {
        let ti = rng.below(2) as usize;
        let ctx = |what: &str| format!("seed {seed} step {step} {what}");
        // --- the operation
        let mut call_started: Option<(u64, Waiting, Handle)> = None;
        let op: Option<Op> = match rng.below(32) {
            0 => Some(Op::Chan(ti)),
            1 => Some(Op::Sock(ti)),
            2 => Some(Op::Event(ti)),
            3 => Some(Op::Port(ti)),
            4 | 5 => pick(&mut rng, &nw.tables[ti]).map(|h| {
                let carry = pick(&mut rng, &nw.tables[ti]).filter(|c| *c != h && rng.chance(30));
                Op::Write(ti, h, b"m".to_vec(), carry.into_iter().collect())
            }),
            6 => pick(&mut rng, &nw.tables[ti]).map(|h| Op::Read(ti, h)),
            7 => pick(&mut rng, &nw.tables[ti]).map(|h| Op::SockWrite(ti, h)),
            8 => pick(&mut rng, &nw.tables[ti]).map(|h| Op::SockRead(ti, h)),
            9 => pick(&mut rng, &nw.tables[ti]).map(|h| {
                let bit = 1 << (24 + rng.below(4));
                let (clear, set) = if rng.chance(50) { (bit, 0) } else { (0, bit) };
                Op::Signal(ti, h, clear, set)
            }),
            10 => match (
                pick(&mut rng, &nw.tables[ti]),
                pick(&mut rng, &nw.tables[ti]),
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
            11 => pick(&mut rng, &nw.tables[ti]).map(|h| Op::Close(ti, h)),
            12 => pick(&mut rng, &nw.tables[ti]).map(|h| Op::Replace(ti, h)),
            13 => pick(&mut rng, &nw.tables[ti]).map(|p| Op::Unbind(ti, p, rng.below(6))),
            14 => pick(&mut rng, &nw.tables[ti]).map(|p| Op::Poll(ti, p)),
            15 => pick(&mut rng, &nw.tables[ti]).map(|p| Op::Rearm(ti, p, rng.below(6))),
            16 => pick(&mut rng, &nw.tables[ti]).map(|p| Op::Queue(ti, p, rng.below(6))),
            17 => pick(&mut rng, &nw.tables[ti])
                .map(|h| Op::Shutdown(ti, h, [1, 2, 3, 2, 0, 4][rng.below(6) as usize])),
            18 | 29 | 30 => {
                // a call: a thread writes a request numbered `txid` on one end of a pair and waits for the reply on that end
                let free: Vec<u64> = (1..=6u64)
                    .filter(|t| {
                        !blocked.contains_key(t)
                            && !matched.contains_key(t)
                            && !polls.iter().any(|(p, _)| p == t)
                    })
                    .collect();
                if pairs.is_empty() || free.is_empty() {
                    None
                } else {
                    let (pt, a, b) = pairs[rng.below(pairs.len() as u64) as usize];
                    let (mine, theirs) = if rng.chance(50) { (a, b) } else { (b, a) };
                    let t = free[rng.below(free.len() as u64) as usize];
                    let call_no = rng.below(4);
                    if let Ok(e) = nw.tables[pt].get(mine) {
                        nw.reg.cx().obs_admit(t).unwrap();
                        let w = Waiting {
                            table: pt,
                            handle: mine,
                            obj: e.obj,
                            kind: Kind::Call(0),
                            none: false,
                        };
                        call_started = Some((t, w, theirs));
                        Some(Op::Call(pt, mine, t, call_no))
                    } else {
                        None
                    }
                }
            }
            19 | 20 => {
                // an answer to a call, by its id (a call that has ended, or whose request is not there yet, is refused)
                if calls.is_empty() {
                    None
                } else {
                    let (ct, _, theirs, id) = calls[rng.below(calls.len() as u64) as usize];
                    Some(Op::Reply(ct, theirs, id))
                }
            }
            21 => Some(if rng.chance(50) {
                Op::Drain(ti)
            } else {
                Op::Sweep
            }),
            22 | 23 => pick(&mut rng, &nw.tables[ti]).map(|h| Op::Dup(ti, h)),
            24 => Some(Op::Proc(ti, 1 + rng.below(4))),
            25 => Some(Op::Thr(ti, 1 + rng.below(4))),
            26 => Some(Op::Press(ti)),
            27 => pick(&mut rng, &nw.tables[ti]).map(|h| match rng.below(4) {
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
            said = (apply(&mut nw, op), String::new());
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
        // the call's thread waits (the write went, and registered its wait in the take that queued the request)
        if let Some((t, mut w, theirs)) = call_started {
            if said.0.starts_with("Ok(") {
                let id: u64 = said.0["Ok(".len()..said.0.len() - 1].parse().unwrap();
                w.kind = Kind::Call(id);
                assert!(
                    nw.reg.cx().obs_call_waits(w.obj, id),
                    "{}",
                    ctx("the call's wait was registered with its request")
                );
                calls.push((w.table, w.handle, theirs, id));
                blocked.insert(t, w);
            }
        }
        // --- the commit of the section: the woken pollers poll. (This model takes nothing: each gives its grant back, and the port wakes the next.)
        for (t, obj) in polls.drain(..) {
            let rec = nw.reg.reg.obs_rec_of(t).unwrap();
            let none = kcore::portwait::Assoc::new();
            if nw.reg.cx().view().port_waiter_leave(rec, &none) {
                nw.reg
                    .cx()
                    .view()
                    .port_finish(obj, &none, true, true, false);
            }
        }
        // --- the bindings made through the handles a section removed end (the kernel's commit does it), then the answer
        let gone = nw.reg.cx().take_gone();
        end_bindings_made_through(&mut nw.reg.cx(), &mut njobs, &gone);
        let note = nw.reg.cx().take_wakes();
        let woken_new: BTreeSet<u64> = note.iter().copied().collect();
        assert_eq!(
            note.len(),
            woken_new.len(),
            "{}",
            ctx("a thread named twice in one answer")
        );

        // --- the comparison
        for t in &woken_new {
            let w = blocked.remove(t).expect("a woken thread was blocked");
            cov.both += 1;
            match w.kind {
                Kind::Call(_) => {
                    cov.call_wakes += 1;
                    if matches!(&op, Some(Op::Reply(..))) {
                        cov.dup_calls += 1;
                    }
                }
                Kind::Poller(_) => cov.poller_wakes += 1,
                Kind::Mask(_) => {}
            }
            if w.none {
                cov.none_wakes += 1;
            }
            let removed = !w.none && nw.tables[w.table].get(w.handle).is_err();
            assert!(
                predicate(&nw.reg.reg, &w) || removed,
                "{}",
                ctx(&format!(
                    "{op:?}: thread {t} ({w:?}) was woken with a false predicate and its handle in place"
                ))
            );
            // a woken poller polls at the next commit (L21b)
            if matches!(w.kind, Kind::Poller(_)) && nw.reg.cx().is_alive(w.obj) {
                polls.push((*t, w.obj));
            }
            assert!(nw.reg.cx().obs_registration(*t).is_none());
            // (OLF5) a wake that a match made left the word; no other wake left one
            let rec = nw.reg.reg.obs_rec_of(*t).unwrap();
            let got = nw.reg.reg.shared().obs_matched(rec);
            let closed_first = !w.none
                && matches!(&op, Some(Op::Close(ct, h) | Op::Replace(ct, h)) if *ct == w.table && *h == w.handle);
            match (w.kind, got) {
                (Kind::Mask(m), Some(word)) => {
                    assert!(
                        word & m != 0 && !closed_first,
                        "{}",
                        ctx(&format!(
                            "{op:?}: thread {t} ({w:?}) has the word {word:#x}"
                        ))
                    );
                    // (one mutation and one settle: the word is the one the object shows)
                    if matches!(op, Some(Op::Signal(..))) {
                        assert_eq!(
                            Some(word),
                            signals_of_object(&nw.reg.reg, w.obj),
                            "{}",
                            ctx("the word of a signal's match")
                        );
                    }
                    cov.latched += 1;
                    matched.insert(*t, word);
                }
                (Kind::Mask(_), None) => assert!(
                    removed || signals_of_object(&nw.reg.reg, w.obj).is_none(),
                    "{}",
                    ctx(&format!(
                        "{op:?}: thread {t} ({w:?}) was matched and has no word"
                    ))
                ),
                (_, got) => assert_eq!(
                    got,
                    None,
                    "{}",
                    ctx(&format!("{op:?}: {w:?} is no mask wait and has a word"))
                ),
            }
        }
        // (OLF5) the woken threads run when they run: the word is still the one of the match, and it is taken once
        for t in 1..=6u64 {
            let Some(&word) = matched.get(&t) else {
                continue;
            };
            let rec = nw.reg.reg.obs_rec_of(t).unwrap();
            assert_eq!(
                nw.reg.reg.shared().obs_matched(rec),
                Some(word),
                "{}",
                ctx(&format!(
                    "{op:?}: the word of thread {t} changed before it ran"
                ))
            );
            if rng.chance(30) {
                assert_eq!(nw.reg.reg.shared().obs_take_matched(rec), Some(word));
                assert_eq!(nw.reg.reg.shared().obs_take_matched(rec), None);
                matched.remove(&t);
                cov.latched_outlived += 1;
            }
        }
        // W4 of the new world
        for (t, w) in &blocked {
            assert!(
                nw.reg.cx().obs_registration(*t).is_some(),
                "{}",
                ctx(&format!(
                    "thread {t} is blocked in the model and in no list"
                ))
            );
            let rec = nw.reg.reg.obs_rec_of(*t).unwrap();
            assert_eq!(
                nw.reg.reg.shared().obs_matched(rec),
                None,
                "{}",
                ctx(&format!("thread {t} is asleep and has a word"))
            );
            let p = predicate(&nw.reg.reg, w);
            // (a poller may sleep with a true predicate only while as many of its port's pollers as it has ready items are woken and yet to poll)
            let woken = polls.iter().filter(|(_, o)| *o == w.obj).count();
            let behind_woken = matches!(w.kind, Kind::Poller(_))
                && woken > 0
                && woken >= port_ready_list(&nw.reg.reg, w.obj).len();
            assert!(
                !p || behind_woken,
                "{}",
                ctx(&format!(
                    "{op:?}: thread {t} ({w:?}) sleeps with a true predicate"
                ))
            );
        }
        // --- the ports and the words
        for id in nw.reg.cx().live_ids().iter().copied() {
            if nw.reg.cx().with_obj(id, |o| matches!(o, KObj::Port(_))) == Some(true) {
                if !port_ready_list(&nw.reg.reg, id).is_empty() {
                    cov.port_lists_nonempty += 1;
                }
                let now = port_ready_list(&nw.reg.reg, id);
                lists.insert(id, now);
                let listed: BTreeSet<u64> = port_ready_list(&nw.reg.reg, id)
                    .into_iter()
                    .filter(|(p, _)| !p)
                    .map(|(_, k)| k)
                    .collect();
                let scan: BTreeSet<u64> = port_scan_ready(&nw.reg.reg, id).into_iter().collect();
                assert_eq!(
                    listed,
                    scan,
                    "{}",
                    ctx("the list is not the scan of the bindings")
                );
            }
        }
        nw.reg
            .cx()
            .obs_audit()
            .unwrap_or_else(|e| panic!("{}", ctx(&format!("{op:?}: audit: {e}"))));
        // --- some threads start to wait (only when their predicate is false, as the kernel does); some give up
        for t in 1..=6u64 {
            // (a woken poller waits again only after it has used its grant, as the kernel's does)
            if !blocked.contains_key(&t)
                && !matched.contains_key(&t)
                && !polls.iter().any(|(p, _)| *p == t)
                && rng.chance(30)
            {
                let Some(h) = pick(&mut rng, &nw.tables[ti]) else {
                    continue;
                };
                let obj = nw.tables[ti].get(h).unwrap().obj;
                let is_port =
                    nw.reg.cx().with_obj(obj, |o| matches!(o, KObj::Port(_))) == Some(true);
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
                if predicate(&nw.reg.reg, &w) {
                    continue; // (the predicate holds: it does not block)
                }
                nw.reg.cx().obs_admit(t).unwrap();
                let okind = match kind {
                    Kind::Mask(m) => ObsKind::Mask(m),
                    Kind::Poller(m) => ObsKind::Poller(m),
                    Kind::Call(_) => unreachable!(),
                };
                let via = via_of(&nw, &w);
                assert!(nw.reg.cx().obs_register(t, obj, okind, via).unwrap());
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
                assert!(nw.reg.cx().obs_forget(t));
                let rec = nw.reg.reg.obs_rec_of(t).unwrap();
                assert_eq!(
                    nw.reg.reg.shared().obs_matched(rec),
                    None,
                    "a wait given up has no word"
                );
                blocked.remove(&t);
            }
        }
    }
    // the end: the ports' objects are closed and everything is quiet
    let _ = (&mut calls, &mut pairs);
}

#[test]
fn observers_wake_exactly_what_the_predicates_say_and_keep_the_ports_in_order() {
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
    assert!(cov.port_lists_nonempty > 100, "{cov:?}");
    assert!(cov.latched > 50 && cov.latched_outlived > 20, "{cov:?}");
    assert!(
        cov.none_wakes > 3 && cov.dup_calls > 20 && cov.other_kinds > 3,
        "{cov:?}"
    );
}

/// OLF5 (SYSCALLS.md `object_wait`): a match writes the word it saw into the waiter's record; whatever happens afterwards the waiter has it, and whichever
/// unlinks the observer first decides.
#[test]
fn a_matched_waiter_keeps_the_word_it_was_matched_with() {
    const B: u32 = 1 << 24;
    const OTHER: u32 = 1 << 25;
    let mut w = World::new(true);
    let World { reg, tables, .. } = &mut w;
    let t = &mut tables[0];
    let h = event_create(&mut reg.cx(), t).unwrap();
    let h2 = t.duplicate(&mut reg.cx(), h, Rights::SAME).unwrap();
    let obj = t.get(h).unwrap().obj;
    let via = |t: &HandleTable, h: Handle| Via {
        table: t.id(),
        handle: h.0,
    };
    let recs: Vec<u32> = (1..=3u64)
        .map(|tid| {
            reg.cx().obs_admit(tid).unwrap();
            reg.reg.obs_rec_of(tid).unwrap()
        })
        .collect();
    let [a, b, c] = recs[..] else { unreachable!() };
    let word = |reg: &kcore::ipc::KOwned, r: u32| reg.reg.shared().obs_matched(r);

    // signalled and at once cleared: the two waiters of the bit have it, the waiter of another bit does not
    for (tid, hh, m) in [(1u64, h, B), (2, h, B), (3, h2, OTHER)] {
        let v = via(t, hh);
        assert!(reg
            .cx()
            .obs_register(tid, obj, ObsKind::Mask(m), v)
            .unwrap());
    }
    object_signal(&mut reg.cx(), t, h2, 0, B).unwrap();
    object_signal(&mut reg.cx(), t, h2, B, 0).unwrap();
    assert_eq!(word(reg, a), Some(B));
    assert_eq!(word(reg, b), Some(B));
    assert_eq!(word(reg, c), None);
    // (a waiter that goes round after a wake of another kind asks whether it is still listed, and then looks at its word)
    assert!(
        !reg.cx().view().still_registered(a),
        "the match unlinked it"
    );
    assert!(reg.cx().view().still_registered(c), "nothing matched it");
    assert!(!reg.cx().obs_forget_rec(a));
    assert_eq!(word(reg, a), Some(B));
    // the match first, the handle closed before the waiter runs: the word stays
    t.close(&mut reg.cx(), h).unwrap();
    assert_eq!(word(reg, a), Some(B));
    assert_eq!(reg.reg.shared().obs_take_matched(a), Some(B));
    assert_eq!(reg.reg.shared().obs_take_matched(a), None);
    // a registration clears the word of an earlier wait
    let v = via(t, h2);
    assert!(reg.cx().obs_register(2, obj, ObsKind::Mask(B), v).unwrap());
    assert_eq!(word(reg, b), None);

    // the handle removed first: no word, and a signal afterwards writes none
    let h3 = t.duplicate(&mut reg.cx(), h2, Rights::SAME).unwrap();
    let v = via(t, h3);
    assert!(reg.cx().obs_register(1, obj, ObsKind::Mask(B), v).unwrap());
    t.close(&mut reg.cx(), h3).unwrap();
    object_signal(&mut reg.cx(), t, h2, 0, B).unwrap();
    assert_eq!(word(reg, a), None);
    assert_eq!(
        word(reg, b),
        Some(B),
        "the one still registered was matched"
    );
    object_signal(&mut reg.cx(), t, h2, B, 0).unwrap();

    // the waiter first (a deadline, a kill, an interrupt: it unlinks itself): no word
    let v = via(t, h2);
    assert!(reg.cx().obs_register(1, obj, ObsKind::Mask(B), v).unwrap());
    assert!(reg.cx().obs_forget_rec(a));
    object_signal(&mut reg.cx(), t, h2, 0, B).unwrap();
    assert_eq!(word(reg, a), None);

    // a port's `object_wait` (its list is under `PORTQ`) is a mask wait like any other
    let p = port_create(&mut reg.cx(), t).unwrap();
    let pobj = t.get(p).unwrap().obj;
    let v = via(t, p);
    assert!(reg
        .cx()
        .obs_register(3, pobj, ObsKind::Mask(signals::READABLE), v)
        .unwrap());
    port_queue(&mut reg.cx(), t, p, 1, [0; 32]).unwrap();
    assert_eq!(
        word(reg, c).map(|s| s & signals::READABLE),
        Some(signals::READABLE)
    );
    assert!(reg.cx().obs_audit().is_ok());
}

// --- WOB3: EDGE bindings against a counter of assertions ---

/// A binding of the reference: what the oracle knows of one EDGE binding, never looking at the port's own state.
#[derive(Clone, Debug)]
struct RefEdge {
    obj: ObjId,
    via: Handle,
    mask: u32,
    oneshot: bool,
    armed: bool,
    /// The bits asserted (and masked) since the last report.
    pending: u32,
}

/// The reference of W-SPEC's amendment of 2026-12-04, item 3: an EDGE binding is listed, once, in first-come order, from the first assertion of a bit of its mask
/// until a poll takes it, and the poll reports every bit asserted since the last report. An assertion is a mutation that writes the bit to 1 whether or not it was
/// 1: a rise seen by comparing every object's word before and after the operation, and the writes that add to what is queued (a message to a channel end, a
/// write that a socket accepts, the bits an event signal sets), which the oracle names from the operation itself.
struct RefPort {
    by_key: BTreeMap<u64, RefEdge>,
    order: Vec<u64>,
    /// The step at which each listed key was listed: bindings listed by one mutation are in an order the contract does not fix (the object's index).
    stamp: BTreeMap<u64, u64>,
    step: u64,
}

impl RefPort {
    fn assert_bits(&mut self, obj: ObjId, bits: u32) {
        if bits == 0 {
            return;
        }
        for (k, b) in self.by_key.iter_mut() {
            if b.obj == obj && b.armed && b.mask & bits != 0 {
                b.pending |= b.mask & bits;
                if !self.order.contains(k) {
                    self.order.push(*k);
                    self.stamp.insert(*k, self.step);
                }
            }
        }
    }
}

fn snapshot(reg: &kcore::object::Registry<kcore::ipc::KObj>) -> BTreeMap<ObjId, u32> {
    reg.live_ids()
        .iter()
        .filter_map(|id| signals_of_object(reg, *id).map(|s| (*id, s)))
        .collect()
}

fn all_handles(w: &World, lists: &[Vec<Handle>]) -> Vec<Handle> {
    lists
        .iter()
        .flatten()
        .copied()
        .filter(|h| w.tables[0].get(*h).is_ok())
        .collect()
}

fn run_edge(seed: u64, cov: &mut Cov) {
    let mut rng = Rng::new(seed ^ 0xed9e);
    let mut w = World::new(true);
    let mut jobs = Jobs::new();
    let t = 0usize;
    let port = port_create(&mut w.reg.cx(), &mut w.tables[t]).unwrap();
    let pobj = w.tables[t].get(port).unwrap().obj;
    let mut chans: Vec<(Handle, Handle)> = Vec::new();
    let mut socks: Vec<(Handle, Handle)> = Vec::new();
    let mut events: Vec<Handle> = Vec::new();
    let mut r = RefPort {
        by_key: BTreeMap::new(),
        order: Vec::new(),
        stamp: BTreeMap::new(),
        step: 0,
    };
    let mut next_key = 1u64;
    let masks = [
        signals::READABLE,
        signals::WRITABLE,
        signals::PEER_CLOSED,
        signals::READABLE | signals::PEER_CLOSED,
        signals::WRITE_CLOSED,
        1 << 24,
        (1 << 24) | (1 << 25),
    ];
    for step in 0..STEPS {
        let ctx = |what: &str| format!("seed {seed} step {step} {what}");
        r.step = step;
        let before = snapshot(&w.reg.reg);
        let mut explicit: Vec<(ObjId, u32)> = Vec::new();
        let mut polled = false;
        let mut closed: Option<Handle> = None;
        let pick_pair = |rng: &mut Rng, v: &[(Handle, Handle)]| {
            let (a, b) = v[rng.below(v.len() as u64) as usize];
            if rng.chance(50) {
                a
            } else {
                b
            }
        };
        match rng.below(18) {
            0 => {
                if let Ok(p) = channel_create(&mut w.reg.cx(), &mut w.tables[t]) {
                    chans.push(p);
                }
            }
            1 => {
                if let Ok(p) = socket_create(&mut w.reg.cx(), &mut w.tables[t]) {
                    socks.push(p);
                }
            }
            2 => {
                if let Ok(e) = event_create(&mut w.reg.cx(), &mut w.tables[t]) {
                    events.push(e);
                }
            }
            3..=5 if !chans.is_empty() => {
                let h = pick_pair(&mut rng, &chans);
                let peer = w.tables[t].get(h).ok().and_then(|e| {
                    w.reg
                        .cx()
                        .with_obj(e.obj, |o| kcore::object::Object::peer(o))
                        .flatten()
                });
                if channel_write(&mut w.reg.cx(), &mut w.tables[t], h, b"m", &[]).is_ok() {
                    // (a message arrived at the peer's end: READABLE is asserted, whether or not it was already 1)
                    explicit.push((peer.unwrap(), signals::READABLE));
                }
            }
            6 if !chans.is_empty() => {
                let h = pick_pair(&mut rng, &chans);
                let obj = w.tables[t].get(h).map(|e| e.obj).ok();
                let closed = channel_peer_closed(&w.reg.reg, &w.tables[t], h);
                let read = channel_read(&mut w.reg.cx(), &mut w.tables[t], h, 64, 4).is_ok();
                let drained =
                    obj.is_some_and(|o| channel_state(&w.reg.reg, o).is_some_and(|s| s.1 == 0));
                if read && closed && drained {
                    // (NR8: the read held the last message, which took PEER_CLOSED of a closed peer's end down, and its commit raised it: asserted again)
                    explicit.push((obj.unwrap(), signals::PEER_CLOSED));
                }
            }
            7 | 8 if !socks.is_empty() => {
                let h = pick_pair(&mut rng, &socks);
                let peer = w.tables[t].get(h).ok().and_then(|e| {
                    w.reg
                        .cx()
                        .with_obj(e.obj, |o| kcore::object::Object::peer(o))
                        .flatten()
                });
                if let Ok(n) = socket_write(&mut w.reg.cx(), &w.tables[t], h, &[1u8; 50]) {
                    if n > 0 {
                        explicit.push((peer.unwrap(), signals::READABLE));
                    }
                }
            }
            9 if !socks.is_empty() => {
                let h = pick_pair(&mut rng, &socks);
                if rng.chance(15) {
                    let _ = socket_shutdown(
                        &mut w.reg.cx(),
                        &w.tables[t],
                        h,
                        [
                            abi::socket_shutdown_how::WRITE,
                            abi::socket_shutdown_how::READ,
                            abi::socket_shutdown_how::BOTH,
                        ][rng.below(3) as usize],
                    );
                } else if socket_read(&mut w.reg.cx(), &w.tables[t], h, 100).is_ok() {
                    // (IPK2, as NR8 for a channel: the read held the pages out, which took READABLE (and PEER_CLOSED of a closed peer's end, with nothing
                    // else queued) down, and its commit raised what is still true: asserted again)
                    let obj = w.tables[t].get(h).unwrap().obj;
                    let now = signals_of_object(&w.reg.reg, obj).unwrap();
                    explicit.push((obj, now & (signals::READABLE | signals::PEER_CLOSED)));
                }
            }
            10 if !events.is_empty() => {
                let h = events[rng.below(events.len() as u64) as usize];
                let bit = 1u32 << (24 + rng.below(2));
                let (clear, set) = if rng.chance(40) { (bit, 0) } else { (0, bit) };
                if object_signal(&mut w.reg.cx(), &w.tables[t], h, clear, set).is_ok() && set != 0 {
                    // (the bit is written to 1 whether or not it was)
                    explicit.push((w.tables[t].get(h).unwrap().obj, set));
                }
            }
            11 | 12 => {
                let c: Vec<Vec<Handle>> = vec![
                    chans.iter().flat_map(|p| [p.0, p.1]).collect(),
                    socks.iter().flat_map(|p| [p.0, p.1]).collect(),
                    events.clone(),
                ];
                let all = all_handles(&w, &c);
                if !all.is_empty() {
                    let h = all[rng.below(all.len() as u64) as usize];
                    let key = next_key;
                    next_key += 1;
                    let mask = masks[rng.below(masks.len() as u64) as usize];
                    let oneshot = rng.chance(35);
                    let flags =
                        abi::port_flags::EDGE | if oneshot { abi::port_flags::ONESHOT } else { 0 };
                    let obj = w.tables[t].get(h).unwrap().obj;
                    let now = signals_of_object(&w.reg.reg, obj).unwrap();
                    let ok = port_bind_flags_in(
                        &mut w.reg.cx(),
                        &w.tables[t],
                        port,
                        h,
                        u64::from(mask),
                        key,
                        flags,
                        &mut jobs,
                    );
                    if ok.is_ok() {
                        // (an EDGE binding reports what is asserted when it is made, once: the first report of epoll's EPOLLET)
                        r.by_key.insert(
                            key,
                            RefEdge {
                                obj,
                                via: h,
                                mask,
                                oneshot,
                                armed: true,
                                pending: now & mask,
                            },
                        );
                        if now & mask != 0 {
                            r.order.push(key);
                            r.stamp.insert(key, step);
                        }
                    }
                }
            }
            13 => {
                let keys: Vec<u64> = r.by_key.keys().copied().collect();
                if !keys.is_empty() {
                    let k = keys[rng.below(keys.len() as u64) as usize];
                    if rng.chance(60) {
                        // (rearm: armed again; the current level is not reported)
                        port_rearm_in(&mut w.reg.cx(), &w.tables[t], port, k, &mut jobs).unwrap();
                        r.by_key.get_mut(&k).unwrap().armed = true;
                    } else if port_unbind(&mut w.reg.cx(), &w.tables[t], port, k).is_ok() {
                        r.by_key.remove(&k);
                        r.order.retain(|x| *x != k);
                    }
                }
            }
            14..=16 => polled = true,
            _ if rng.chance(40) => {
                // close one handle (not the port's)
                let c: Vec<Vec<Handle>> = vec![
                    chans.iter().flat_map(|p| [p.0, p.1]).collect(),
                    socks.iter().flat_map(|p| [p.0, p.1]).collect(),
                    events.clone(),
                ];
                let all = all_handles(&w, &c);
                if !all.is_empty() {
                    let h = all[rng.below(all.len() as u64) as usize];
                    if w.tables[t].close(&mut w.reg.cx(), h).is_ok() {
                        closed = Some(h);
                    }
                }
            }
            _ => {}
        }
        let gone = w.reg.cx().take_gone();
        end_bindings_made_through(&mut w.reg.cx(), &mut jobs, &gone);
        // the reference: the bindings made through a closed handle end
        if let Some(h) = closed {
            let dead: Vec<u64> = r
                .by_key
                .iter()
                .filter(|(_, b)| b.via == h)
                .map(|(k, _)| *k)
                .collect();
            for k in dead {
                r.by_key.remove(&k);
                r.order.retain(|x| *x != k);
            }
        }
        // the reference: every rise, and every explicit assertion
        let after = snapshot(&w.reg.reg);
        for (id, now) in &after {
            let rose = now & !before.get(id).copied().unwrap_or(0);
            r.assert_bits(*id, rose);
        }
        for (id, bits) in &explicit {
            if before.get(id).copied().unwrap_or(0) & bits != 0 {
                cov.edge_reasserted += 1; // (a bit written to 1 that was up already: no rise)
            }
            r.assert_bits(*id, *bits);
        }
        w.reg.cx().take_wakes();
        // (a binding whose object is gone is pruned by the port's next call: it is not in the reference either)
        let dead_keys: Vec<u64> = r
            .by_key
            .iter()
            .filter(|(_, b)| !w.reg.cx().is_alive(b.obj))
            .map(|(k, _)| *k)
            .collect();
        for k in dead_keys {
            r.by_key.remove(&k);
            r.order.retain(|x| *x != k);
        }
        if polled {
            let got = port_poll_in(&mut w.reg.cx(), &w.tables[t], port, &mut jobs).unwrap();
            let want = if r.order.is_empty() {
                None
            } else {
                // (the oldest: any of those listed at the earliest step)
                let first = r.order.iter().map(|k| r.stamp[k]).min().unwrap();
                let k = match got {
                    Some((gk, _)) if r.order.contains(&gk) && r.stamp[&gk] == first => gk,
                    _ => r.order[0],
                };
                r.order.retain(|x| *x != k);
                let b = r.by_key.get_mut(&k).unwrap();
                let rep = b.pending;
                b.pending = 0;
                if b.oneshot {
                    b.armed = false;
                }
                cov.edge_reports += 1;
                if rep.count_ones() > 1 {
                    cov.edge_coalesced += 1;
                }
                Some((k, rep))
            };
            assert_eq!(got, want, "{}", ctx("the poll"));
            w.reg.cx().take_wakes();
        }
        // the list: an EDGE binding is listed exactly while the reference has a bit pending for it, in the reference's order
        let listed: Vec<u64> = port_ready_list(&w.reg.reg, pobj)
            .into_iter()
            .map(|(_, k)| k)
            .collect();
        assert!(
            listed.windows(2).all(|p| r.stamp[&p[0]] <= r.stamp[&p[1]]),
            "{}",
            ctx(&format!(
                "the ready list {listed:?} is not first come first"
            ))
        );
        assert_eq!(
            listed.iter().copied().collect::<BTreeSet<_>>(),
            r.order.iter().copied().collect::<BTreeSet<_>>(),
            "{}",
            ctx("the ready list is the reference's pending EDGE bindings")
        );
        let scan: BTreeSet<u64> = port_scan_ready(&w.reg.reg, pobj).into_iter().collect();
        assert_eq!(
            scan,
            r.order.iter().copied().collect::<BTreeSet<_>>(),
            "{}",
            ctx("the scan of the bindings")
        );
        w.reg
            .cx()
            .obs_audit()
            .unwrap_or_else(|e| panic!("{}", ctx(&format!("audit: {e}"))));
    }
}

#[test]
fn edge_bindings_report_the_assertions_since_the_last_report() {
    let mut cov = Cov::default();
    for seed in 1..=SEEDS {
        run_edge(seed, &mut cov);
    }
    eprintln!("{cov:?}");
    // (the walk reaches what it claims to check: many reports, and reports of several bits coalesced)
    assert!(cov.edge_reports > 200, "{cov:?}");
    assert!(
        cov.edge_coalesced > 5 && cov.edge_reasserted > 100,
        "{cov:?}"
    );
}

// ---- WN1: a wake past an answer's room goes on the answer's chain, linked through the observer records ----

/// An event and `n` admitted threads (1..=n), each waiting for bit 24 of it.
fn chain_world(n: u64) -> (World, Handle, ObjId) {
    let mut w = World::new(true);
    let h = event_create(&mut w.reg.cx(), &mut w.tables[0]).unwrap();
    let obj = w.tables[0].get(h).unwrap().obj;
    for t in 1..=n {
        w.reg.cx().obs_admit(t).unwrap();
        chain_wait(&mut w, h, obj, t);
    }
    (w, h, obj)
}

fn chain_wait(w: &mut World, h: Handle, obj: ObjId, t: u64) {
    let via = Via {
        table: w.tables[0].id(),
        handle: h.0,
    };
    assert!(w
        .reg
        .cx()
        .obs_register(t, obj, ObsKind::Mask(1 << 24), via)
        .unwrap());
}

/// Clear bit 24 and set it, over a view with `ans`.
fn chain_fire(w: &mut World, h: Handle, ans: &mut Answer) {
    let mut v = View::new(w.reg.reg.shared(), &w.reg.reg.timers, ans);
    kcore::ipc::hot::object_signal(&mut v, &w.tables[0], h, 1 << 24, 0).unwrap();
    kcore::ipc::hot::object_signal(&mut v, &w.tables[0], h, 0, 1 << 24).unwrap();
}

fn drain(w: &World, ans: &mut Answer) -> Vec<u64> {
    let mut woken = Vec::new();
    ans.drain_wakes(w.reg.reg.shared().recs(), &mut |t| woken.push(t));
    woken
}

#[test]
fn a_wake_is_chained_and_delivered_once() {
    let (mut w, h, _) = chain_world(3);
    let mut ans = Answer::new();
    chain_fire(&mut w, h, &mut ans);
    assert!(!ans.is_empty(), "a chain is something to act on");
    assert_eq!(drain(&w, &mut ans), vec![1, 2, 3], "in arrival order");
    assert!(ans.is_empty(), "the chain is empty afterwards");
    assert_eq!(drain(&w, &mut ans), Vec::<u64>::new(), "once");
    for t in 1..=3 {
        let rec = w.reg.reg.obs_rec_of(t).unwrap();
        assert!(!w.reg.reg.shared().recs().wake_queued(rec));
    }
    // (the records are free to be chained again)
    let obj = w.tables[0].get(h).unwrap().obj;
    let mut v = View::new(w.reg.reg.shared(), &w.reg.reg.timers, &mut ans);
    kcore::ipc::hot::object_signal(&mut v, &w.tables[0], h, 1 << 24, 0).unwrap();
    chain_wait(&mut w, h, obj, 2);
    chain_fire(&mut w, h, &mut ans);
    assert_eq!(drain(&w, &mut ans), vec![2]);
}

#[test]
fn a_record_matched_twice_before_delivery_is_woken() {
    let (mut w, h, obj) = chain_world(1);
    let mut first = Answer::new();
    let mut second = Answer::new();
    chain_fire(&mut w, h, &mut first);
    // (it registers again, the bit cleared, and another section matches it before the first delivers)
    let mut v = View::new(w.reg.reg.shared(), &w.reg.reg.timers, &mut second);
    kcore::ipc::hot::object_signal(&mut v, &w.tables[0], h, 1 << 24, 0).unwrap();
    chain_wait(&mut w, h, obj, 1);
    chain_fire(&mut w, h, &mut second);
    assert!(
        second.is_empty(),
        "the record is on the first answer's chain: its owner wakes it"
    );
    assert_eq!(drain(&w, &mut first), vec![1]);
    assert_eq!(drain(&w, &mut second), Vec::<u64>::new());
}

#[test]
fn a_retired_record_on_a_chain_wakes_nobody_it_should_not() {
    // retired and not handed out again: nobody
    let (mut w, h, _) = chain_world(2);
    let mut ans = Answer::new();
    chain_fire(&mut w, h, &mut ans);
    w.reg.cx().obs_retire(1);
    assert_eq!(drain(&w, &mut ans), vec![2], "never a freed id");

    // retired and handed to a new thread, which is matched while the record is still chained: the new thread, once
    let (mut w, h, obj) = chain_world(2);
    let mut ans = Answer::new();
    chain_fire(&mut w, h, &mut ans);
    let rec = w.reg.reg.obs_rec_of(1).unwrap();
    w.reg.cx().obs_retire(1);
    assert_eq!(w.reg.cx().obs_admit(9).unwrap(), rec, "the record again");
    let mut other = Answer::new();
    let mut v = View::new(w.reg.reg.shared(), &w.reg.reg.timers, &mut other);
    kcore::ipc::hot::object_signal(&mut v, &w.tables[0], h, 1 << 24, 0).unwrap();
    chain_wait(&mut w, h, obj, 9);
    chain_fire(&mut w, h, &mut other);
    assert!(other.is_empty(), "the flag is still the first chain's");
    assert_eq!(drain(&w, &mut ans), vec![9, 2]);
}

/// WN2: a thread's own section has its two rooms of `OWN_NOTES` entries from the start and keeps them across calls; it has no room for thread ids or
/// ports.
#[test]
fn a_threads_own_section_has_its_rooms_and_keeps_them() {
    use kcore::observe::{Section, OWN_NOTES};
    let mut s = Section::new_own().expect("memory");
    assert!(s.own_of_thread() && !Section::new().own_of_thread());
    for _ in 0..2 {
        let a = s.answer();
        assert!(a.gone().capacity() >= OWN_NOTES && a.release().capacity() >= OWN_NOTES);
        s.clear_call();
    }
}

/// WN3: a thread's own section is what a wait that sleeps runs on: asleep it keeps its two rooms (`idle` gives nothing back), and it has no room for
/// thread ids and makes none, so every wake it collects goes on its chain.
#[test]
fn a_threads_own_section_keeps_its_rooms_asleep_and_chains_every_wake() {
    use kcore::observe::{Section, OWN_NOTES};
    let (mut w, h, _) = chain_world(2);
    let mut s = Section::new_own().expect("memory");
    s.idle();
    let a = s.answer();
    assert!(a.gone().capacity() >= OWN_NOTES && a.release().capacity() >= OWN_NOTES);
    chain_fire(&mut w, h, a);
    assert_eq!(drain(&w, a), vec![1, 2]);
    s.clear_call();
    let a = s.answer();
    assert!(a.gone().capacity() >= OWN_NOTES && a.release().capacity() >= OWN_NOTES);
}

/// HR2: the close of a channel end needs no room in the section it runs on. Closed on a thread's own section (room for `OWN_NOTES` notes and no thread id),
/// with far more threads waiting on the peer than that: every one is on the answer's chain, and the close leaves no note and no reference behind. This is
/// what lets a destroyed pager's kernel end be closed on the payment's section, whatever section that is.
#[test]
fn a_close_on_a_threads_own_section_wakes_more_waiters_than_it_has_room_for() {
    use kcore::observe::{Section, OWN_NOTES};
    // (the host registry has 64 wait records)
    const WAITERS: u64 = 60;
    let mut w = World::new(true);
    let (a, b) = channel_create(&mut w.reg.cx(), &mut w.tables[0]).unwrap();
    let obj = w.tables[0].get(a).unwrap().obj;
    let via = Via {
        table: w.tables[0].id(),
        handle: a.0,
    };
    for t in 1..=WAITERS {
        w.reg.cx().obs_admit(t).unwrap();
        assert!(w
            .reg
            .cx()
            .obs_register(t, obj, ObsKind::Mask(signals::PEER_CLOSED), via)
            .unwrap());
    }
    let mut own = Section::new_own().expect("memory");
    w.tables[0]
        .close(&mut Kobjs::new(&w.reg.reg, &mut own), b)
        .unwrap();
    assert!(WAITERS > OWN_NOTES as u64);
    assert!(own.answer().gone().is_empty() && own.answer().release().is_empty());
    assert_eq!(own.answer().gone_short(), 0);
    assert_eq!(drain(&w, own.answer()), (1..=WAITERS).collect::<Vec<_>>());
}
