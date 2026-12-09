//! TTB2: the donation graph with a node and a lock per thread (`kcore::donate`), against **today's graph as the reference** (`common::donate_ref`: one graph, one
//! lock, every operation run to its end). Random edges, base changes, removals and hand-overs are applied to both, the new one with its walks run step by step
//! and, in the second test, **interleaved** (several walks in flight at once, started and stepped in random order); at every quiescent point each thread's
//! effective priority is the reference's, the audit of the new graph (DN1 to DN3, the lists of donors, the summaries) holds, and a refusal (a cycle, a chain over
//! eight, an edge from a thread that already lends) is made exactly when the reference refuses.
mod common;
use common::donate_ref::Donations as Reference;
use common::Rng;
use kcore::donate::{self, host::HostGraph, Change, DonateError, Kind, Walk, MAX_DONATION_DEPTH};
use kcore::futex::Key;
use std::collections::BTreeMap;

/// The threads of a world: all in the graph from the start; `joined` are the ones the reference knows (an unjoined thread is untouched by the test).
struct World {
    g: HostGraph,
    r: Reference,
    joined: Vec<u64>,
    pool: Vec<u64>,
    /// What the sink was told last, per thread.
    told: BTreeMap<u64, u8>,
}

const THREADS: u64 = 40;

impl World {
    fn new() -> World {
        let mut g = HostGraph::new();
        for t in 1..=THREADS {
            g.add(t, 1);
        }
        World {
            g,
            r: Reference::new(),
            joined: Vec::new(),
            pool: (1..=THREADS).rev().collect(),
            told: BTreeMap::new(),
        }
    }

    fn join(&mut self, base: u8) {
        let Some(t) = self.pool.pop() else {
            return;
        };
        let mut told = std::mem::take(&mut self.told);
        donate::set_base(&self.g, t, base, &mut |c| {
            told.insert(c.tid, c.eff);
        });
        self.told = told;
        self.r.add_thread(t, base).unwrap();
        self.joined.push(t);
    }

    /// The two graphs agree on every joined thread's effective priority and edge, and the new one's audit holds; what the sink was told last is right.
    fn check(&self, what: &str) {
        for &t in &self.joined {
            assert_eq!(donate::eff(&self.g, t), self.r.eff(t), "{what}: eff of {t}");
            assert_eq!(
                donate::target(&self.g, t),
                self.r.target(t),
                "{what}: the edge of {t}"
            );
            if let Some(&told) = self.told.get(&t) {
                assert_eq!(
                    Some(told),
                    self.r.eff(t),
                    "{what}: what thread {t} was last told"
                );
            }
        }
        self.g
            .audit()
            .unwrap_or_else(|e| panic!("{what}: audit: {e}"));
    }
}

fn key(i: u64) -> Key {
    Key::private(1, 0x1000 + 8 * i)
}

/// The two graphs' refusals, as text (they are two types).
fn refusal<E: std::fmt::Debug>(e: Option<E>) -> String {
    format!("{e:?}")
}

#[test]
fn random_walk_against_the_old_graph() {
    for seed in 0..200u64 {
        let mut rng = Rng::new(seed);
        let mut w = World::new();
        for _ in 0..6 {
            w.join((rng.next() % 64) as u8);
        }
        for step in 0..250 {
            let what = format!("seed {seed} step {step}");
            let n = w.joined.len();
            let pick = |rng: &mut Rng, w: &World| w.joined[rng.next() as usize % w.joined.len()];
            let mut told = std::mem::take(&mut w.told);
            match rng.next() % 10 {
                0 | 1 => {
                    w.told = told;
                    w.join((rng.next() % 64) as u8);
                    w.check(&what);
                    continue;
                }
                2 => {
                    let t = pick(&mut rng, &w);
                    let b = (rng.next() % 64) as u8;
                    donate::set_base(&w.g, t, b, &mut |c| {
                        told.insert(c.tid, c.eff);
                    });
                    w.r.set_base(t, b);
                }
                3 | 4 if n >= 2 => {
                    let (from, to) = (pick(&mut rng, &w), pick(&mut rng, &w));
                    let kind = match rng.next() % 3 {
                        0 => Kind::Call,
                        1 => Kind::Fence,
                        _ => Kind::Pi(key(rng.next() % 3)),
                    };
                    let res = donate::donate(&w.g, (from, to), kind, &mut |c| {
                        told.insert(c.tid, c.eff);
                    });
                    let want = w.r.donate(from, to);
                    assert_eq!(
                        refusal(res.err()),
                        refusal(want.err()),
                        "{what}: donate {from} -> {to}: the refusals differ"
                    );
                }
                5 => {
                    let t = pick(&mut rng, &w);
                    donate::revoke(&w.g, t, &mut |c| {
                        told.insert(c.tid, c.eff);
                    });
                    w.r.revoke(t);
                }
                6 | 7 if n >= 2 => {
                    // the unlock's hand-over: `new` ends its own donation, then some of the donors of `old` move to it
                    let (old, new) = (pick(&mut rng, &w), pick(&mut rng, &w));
                    if old != new {
                        let mut sink = |c: Change| {
                            told.insert(c.tid, c.eff);
                        };
                        donate::revoke(&w.g, new, &mut sink);
                        w.r.revoke(new);
                        // (the donors are named first, in the list's order; each moved one is looked up again)
                        let mut donors = Vec::new();
                        let mut d = donate::first_donor(&w.g, old);
                        while let Some((x, _)) = d {
                            donors.push(x);
                            // (take it off to find the next, put it back after)
                            donate::revoke_edge(&w.g, x, |o| o.to == old, &mut |_| {});
                            d = donate::first_donor(&w.g, old);
                        }
                        // (the donors were taken off for the listing: the reference still has them, the new graph is put back as it was)
                        for &x in &donors {
                            donate::donate(&w.g, (x, old), Kind::Call, &mut |_| {}).ok();
                        }
                        for &x in &donors {
                            if x == new || rng.next().is_multiple_of(4) {
                                continue;
                            }
                            let out = donate::out_of(&w.g, x);
                            if out.is_none_or(|o| o.to != old) {
                                continue;
                            }
                            donate::revoke_edge(&w.g, x, |o| o.to == old, &mut sink);
                            donate::donate(&w.g, (x, new), Kind::Call, &mut sink).unwrap();
                            w.r.revoke(x);
                            w.r.donate(x, new).unwrap();
                        }
                    }
                }
                8 if n > 8 => {
                    // a thread leaves: its edges lapse (the reference forgets it); nothing is made to or from it afterwards
                    let i = rng.next() as usize % n;
                    let t = w.joined.swap_remove(i);
                    donate::gone(&w.g, t, &mut |c| {
                        told.insert(c.tid, c.eff);
                    });
                    told.remove(&t);
                    w.r.remove_thread(t);
                }
                _ => {}
            }
            w.told = told;
            w.check(&what);
        }
    }
}

/// **Walks interleaved** step by step: base changes and the ends of edges are begun and stepped in random order, several in flight at once (a walk stopped
/// between two nodes while another changes the same chain), and drained; edges are made only when nothing is in flight (a made edge's check reads heights that
/// a pending walk may not have carried yet). At the end the priorities are the reference's, where the reference applied the same operations one after the other.
#[test]
fn walks_interleaved_step_by_step_end_with_the_references_priorities() {
    for seed in 0..300u64 {
        let mut rng = Rng::new(seed ^ 0xabcd);
        let mut w = World::new();
        for _ in 0..16 {
            w.join((rng.next() % 64) as u8);
        }
        for round in 0..40 {
            let what = format!("seed {seed} round {round}");
            // some edges, one after the other, made to completion
            for _ in 0..(1 + rng.next() % 6) {
                let from = w.joined[rng.next() as usize % w.joined.len()];
                let to = w.joined[rng.next() as usize % w.joined.len()];
                let mut told = std::mem::take(&mut w.told);
                let res = donate::donate(&w.g, (from, to), Kind::Call, &mut |c| {
                    told.insert(c.tid, c.eff);
                });
                w.told = told;
                let want = w.r.donate(from, to);
                assert_eq!(
                    refusal(res.err()),
                    refusal(want.err()),
                    "{what}: donate {from} -> {to}"
                );
            }
            w.check(&format!("{what}: after the edges"));
            // walks in flight: begun and stepped in random order
            let mut flying: Vec<Walk> = Vec::new();
            let mut ops = 1 + rng.next() % 8;
            let mut guard = 0;
            let mut told = std::mem::take(&mut w.told);
            while (ops > 0 || !flying.is_empty()) && guard < 1000 {
                guard += 1;
                if ops > 0 && (flying.is_empty() || rng.next().is_multiple_of(3)) {
                    ops -= 1;
                    let t = w.joined[rng.next() as usize % w.joined.len()];
                    let mut sink = |c: Change| {
                        told.insert(c.tid, c.eff);
                    };
                    if rng.next().is_multiple_of(2) {
                        let b = (rng.next() % 64) as u8;
                        flying.push(donate::set_base_begin(&w.g, t, b, &mut sink));
                        w.r.set_base(t, b);
                    } else {
                        let (_, walk) = donate::revoke_begin(&w.g, t, |_| true, &mut sink);
                        flying.push(walk);
                        w.r.revoke(t);
                    }
                } else {
                    let i = rng.next() as usize % flying.len();
                    let mut walk = flying.swap_remove(i);
                    let step = walk.step(&w.g, &mut |c| {
                        told.insert(c.tid, c.eff);
                    });
                    if step == donate::Step::More {
                        flying.push(walk);
                    }
                }
            }
            w.told = told;
            assert!(guard < 1000, "{what}: the walks did not end");
            w.check(&format!("{what}: drained"));
        }
    }
}

#[test]
fn a_boost_propagates_the_whole_chain_and_drops_back() {
    let mut g = HostGraph::new();
    for (t, b) in [(1, 50), (2, 10), (3, 10), (4, 10)] {
        g.add(t, b);
    }
    let mut told = Vec::new();
    donate::donate(&g, (3, 4), Kind::Call, &mut |c| told.push(c)).unwrap();
    donate::donate(&g, (2, 3), Kind::Call, &mut |c| told.push(c)).unwrap();
    assert!(told.is_empty(), "equal priorities change nothing");
    let eff = |t| donate::eff(&g, t);
    assert_eq!((eff(2), eff(3), eff(4)), (Some(10), Some(10), Some(10)));
    donate::donate(&g, (1, 2), Kind::Call, &mut |c| told.push(c)).unwrap();
    assert_eq!(
        told.iter().map(|c| (c.tid, c.eff)).collect::<Vec<_>>(),
        vec![(2, 50), (3, 50), (4, 50)],
        "the boost runs up the chain, in order"
    );
    told.clear();
    donate::revoke(&g, 1, &mut |c| told.push(c));
    assert_eq!(told.len(), 3);
    assert_eq!((eff(2), eff(3), eff(4)), (Some(10), Some(10), Some(10)));
    g.audit().unwrap();
}

#[test]
fn cycles_and_over_long_chains_are_refused_and_change_nothing() {
    let mut g = HostGraph::new();
    for t in 1..=12 {
        g.add(t, t as u8);
    }
    let d = |from, to| donate::donate(&g, (from, to), Kind::Call, &mut |_| {});
    assert_eq!(
        d(1, 1).err(),
        Some(DonateError::Cycle),
        "a thread cannot lend to itself"
    );
    d(1, 2).unwrap();
    assert_eq!(d(2, 1).err(), Some(DonateError::Cycle));
    // a chain of exactly MAX_DONATION_DEPTH hops is allowed, one more is refused, and nothing changes
    for t in 2..=MAX_DONATION_DEPTH as u64 {
        d(t, t + 1).unwrap();
    }
    assert_eq!(
        d(MAX_DONATION_DEPTH as u64 + 1, MAX_DONATION_DEPTH as u64 + 2).err(),
        Some(DonateError::TooDeep)
    );
    assert_eq!(donate::target(&g, MAX_DONATION_DEPTH as u64 + 1), None);
    g.audit().unwrap();
    assert_eq!(d(1, 3).err(), Some(DonateError::AlreadyDonating));
    assert_eq!(d(99, 1).err(), Some(DonateError::NoThread));
    // a thread with donors below it counts them: 1 is the foot of a chain of 8 edges already, so nothing can lend to it
    assert_eq!(
        d(12, 1).err(),
        Some(DonateError::TooDeep),
        "the chain below counts, as the old graph counted it"
    );
    g.audit().unwrap();
}

/// A waiter of a PI futex lends with the key of the futex, which the owner's death finds through its donors (`first_donor`); the edges of calls carry none; a
/// move of the edge keeps the key, and a revoke drops it.
#[test]
fn the_edge_of_a_pi_waiter_carries_its_futex_and_the_owner_finds_it() {
    let mut g = HostGraph::new();
    for t in 1..=6 {
        g.add(t, t as u8);
    }
    let (ka, kb) = (key(1), key(2));
    let s = &mut |_: Change| {};
    donate::donate(&g, (2, 1), Kind::Pi(ka), s).unwrap();
    donate::donate(&g, (3, 1), Kind::Call, s).unwrap();
    donate::donate(&g, (4, 1), Kind::Pi(kb), s).unwrap();
    let mut found = Vec::new();
    while let Some((donor, kind)) = donate::first_donor(&g, 1) {
        if let Kind::Pi(k) = kind {
            found.push((donor, k));
        }
        donate::revoke_to(&g, donor, 1, s);
    }
    found.sort();
    assert_eq!(
        found,
        vec![(2, ka), (4, kb)],
        "every donor is found, with its futex"
    );
    assert_eq!(donate::first_donor(&g, 1), None);
    g.audit().unwrap();
    // the key survives a move of the edge (a hand-over), and goes with a revoke
    donate::donate(&g, (2, 1), Kind::Pi(ka), s).unwrap();
    let out = donate::revoke_edge(&g, 2, |o| o.to == 1, s).unwrap();
    donate::donate(&g, (2, 5), out.kind, s).unwrap();
    assert_eq!(donate::out_of(&g, 2).map(|o| o.kind), Some(Kind::Pi(ka)));
    assert_eq!(donate::first_donor(&g, 5), Some((2, Kind::Pi(ka))));
    donate::revoke(&g, 2, s);
    assert_eq!(donate::out_of(&g, 2), None);
    g.audit().unwrap();
}

/// A thread that has gone ends every edge in and out and takes none after (DN3), and a walk that meets it stops.
#[test]
fn a_thread_that_leaves_ends_every_edge_and_takes_none_after() {
    let mut g = HostGraph::new();
    for t in 1..=5 {
        g.add(t, 10 * t as u8);
    }
    let s = &mut |_: Change| {};
    donate::donate(&g, (5, 2), Kind::Call, s).unwrap();
    donate::donate(&g, (4, 2), Kind::Fence, s).unwrap();
    donate::donate(&g, (2, 1), Kind::Call, s).unwrap();
    assert_eq!(donate::eff(&g, 1), Some(50));
    donate::gone(&g, 2, s);
    assert_eq!(donate::target(&g, 2), None);
    assert_eq!(donate::target(&g, 5), None);
    assert_eq!(donate::target(&g, 4), None);
    assert_eq!(donate::eff(&g, 1), Some(10), "the chain through 2 lapsed");
    assert_eq!(
        donate::donate(&g, (3, 2), Kind::Call, s).err(),
        Some(DonateError::NoThread)
    );
    assert_eq!(
        donate::donate(&g, (2, 3), Kind::Call, s).err(),
        Some(DonateError::NoThread)
    );
    g.audit().unwrap();
}
