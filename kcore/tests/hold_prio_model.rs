//! STR14 (D23 rule B, OD444): what a hold lends to its holder, against a reference recomputed from scratch at every step.
//!
//! **The reference** ([`Rf`]) knows nothing of counts, masks, generations or walks: it is a set of edges (`from -> (to, kind)`, a hold's node being a node like a thread, with base
//! priority 0), and the effective priority of every node is the **least fixed point** of `eff(x) = max(base(x), eff(d) for every d whose edge goes to x)`, computed by recursion over the
//! edges each time it is asked. An edge is refused as the graph's rule says (SCHED-SMP-SPEC 4.8), judged from scratch: a cycle if `to`'s chain of out-edges reaches `from`, else a
//! chain too long if the longest path through the new edge (the longest chain of donors below `from`, the edge, the chain above `to`) is past `MAX_DONATION_DEPTH`. A hold has two
//! edges' worth of length (waiter to node, node to holder), `hold -> holder` is made first, and a hold whose `HoldOwner` edge was refused lends nothing until the next contended
//! acquire or hand-over makes it again. While nothing has ever been refused the reference is also computed **without nodes** (a thread queued on a hold is blocked on the hold's
//! holder), and the two agree.
//!
//! **The run**: random sequences of queue, leave (kill or interrupt), release, abolish (in batches of two), `set_base` of any thread (a queued one included) and call-edge donate and
//! revoke to and from waiters and holders, applied to `kcore::hold` over `VecQueue` and the host graph. **At every step**: every node's effective priority equals the reference's,
//! every thread's and node's edge is the reference's (so an edge is refused exactly when the reference refuses it), the refusals the operation reported are the reference's, the grants
//! are in the order of the queue, `donate::audit` holds with the hold nodes in it, and `HoldState::audit` agrees with the queue.
//!
//! **Fixed tests** are the D23 cases (a waiter behind the first raised by a donation, by `set_base`; the transitive chain; the falls) and the refusals (a ring through a hold, a
//! `hold -> holder` refused for depth and made again, a refusal returned to the caller to count).
//!
//! **Mutation checks** (each made by hand in `kcore/src/hold.rs`, `cargo test --features std-cells --test hold_prio_model` run, and undone; each makes the model fail):
//! * the hold node's edge not moved at a hand-over (`release` without `end_owner`): the old holder keeps the lend, and the new one lacks it;
//! * a leave that keeps its edge (`leave` without the revoke of the waiter's edge to the node): the waiter is still lending after it is gone;
//! * `me -> hold` made before `hold -> holder` (`acquire` with the two lines swapped): the refusal falls on the node's edge, not the waiter's, so the other waiters lend nothing.
use kcore::donate::{self, host::HostGraph, Kind, MAX_DONATION_DEPTH};
use kcore::hold::{Acquired, HoldState, VecQueue};
use kcore::sched::{Prio, Tid};
use std::collections::BTreeMap;

// ---- the reference ----

#[derive(Default, Clone)]
struct Rf {
    base: BTreeMap<Tid, Prio>,
    out: BTreeMap<Tid, (Tid, Kind)>,
}

impl Rf {
    fn eff(&self, x: Tid) -> Prio {
        let mut e = self.base.get(&x).copied().unwrap_or(0);
        for (&d, &(to, _)) in &self.out {
            if to == x {
                e = e.max(self.eff(d));
            }
        }
        e
    }

    /// The chain of nodes from `x` along the out-edges (`x` first).
    fn above(&self, x: Tid) -> Vec<Tid> {
        let mut v = vec![x];
        let mut cur = x;
        while let Some(&(to, _)) = self.out.get(&cur) {
            v.push(to);
            cur = to;
            assert!(v.len() < 64, "the reference's graph has a ring");
        }
        v
    }

    /// The most edges of a path that ends at `x`.
    fn below(&self, x: Tid) -> usize {
        self.out
            .iter()
            .filter(|(_, &(to, _))| to == x)
            .map(|(&d, _)| 1 + self.below(d))
            .max()
            .unwrap_or(0)
    }

    /// Make the edge as the graph's rule says: `Err(true)` is a refusal that is counted (a cycle or a chain too long).
    fn edge(&mut self, from: Tid, to: Tid, kind: Kind) -> Result<(), bool> {
        assert!(!self.out.contains_key(&from), "{from} lends already");
        if from == to {
            return Err(true);
        }
        let chain = self.above(to);
        if chain.contains(&from) {
            return Err(true);
        }
        if self.below(from) + 1 + (chain.len() - 1) > MAX_DONATION_DEPTH {
            return Err(true);
        }
        self.out.insert(from, (to, kind));
        Ok(())
    }

    fn cut(&mut self, from: Tid) {
        self.out.remove(&from);
    }
}

/// A hold in the reference: the node, the holder, the queue, and the holder the node lends to.
#[derive(Clone)]
struct RHold {
    node: Tid,
    holder: Option<Tid>,
    queue: Vec<Tid>,
    owner: Option<Tid>,
}

impl RHold {
    /// `hold -> holder`, one attempt, if the hold has none and somebody holds and waits.
    fn make_owner(&mut self, rf: &mut Rf) -> bool {
        let mut refused = false;
        if self.owner.is_none() && !self.queue.is_empty() {
            if let Some(h) = self.holder {
                match rf.edge(self.node, h, Kind::HoldOwner) {
                    Ok(()) => self.owner = Some(h),
                    Err(c) => refused |= c,
                }
            }
        }
        refused
    }

    fn end_owner(&mut self, rf: &mut Rf) {
        if self.owner.take().is_some() {
            rf.cut(self.node);
        }
    }
}

// ---- the world under test ----

struct Hold {
    st: HoldState,
    q: VecQueue,
    /// The queue's node of each queued thread.
    qid: BTreeMap<Tid, usize>,
}

struct World {
    g: HostGraph,
    holds: Vec<Hold>,
    rf: Rf,
    rholds: Vec<RHold>,
    /// A thread in a call (the edge may have been refused).
    calling: BTreeMap<Tid, Tid>,
    threads: Vec<Tid>,
    /// Refusals so far (the node-less cross-check holds while there are none).
    refused: u32,
}

impl World {
    fn new(prios: &[Prio], holds: usize) -> World {
        let mut g = HostGraph::new();
        let mut rf = Rf::default();
        let mut threads = vec![];
        for (i, &p) in prios.iter().enumerate() {
            let t = i as Tid + 1;
            g.add(t, p);
            rf.base.insert(t, p);
            threads.push(t);
        }
        let mut w = World {
            g,
            holds: vec![],
            rf,
            rholds: vec![],
            calling: BTreeMap::new(),
            threads,
            refused: 0,
        };
        for _ in 0..holds {
            w.new_hold();
        }
        w
    }

    fn new_hold(&mut self) {
        let node = self.g.make_hold();
        self.rf.base.insert(node, 0);
        self.holds.push(Hold {
            st: HoldState::new(node),
            q: VecQueue::default(),
            qid: BTreeMap::new(),
        });
        self.rholds.push(RHold {
            node,
            holder: None,
            queue: vec![],
            owner: None,
        });
    }

    fn blocked(&self, t: Tid) -> bool {
        self.calling.contains_key(&t) || self.rholds.iter().any(|h| h.queue.contains(&t))
    }

    fn acquire(&mut self, t: Tid, h: usize) {
        let (hold, rh) = (&mut self.holds[h], &mut self.rholds[h]);
        let id = hold.q.make(t);
        let mut refused = 0u32;
        let got = hold
            .st
            .acquire(&mut hold.q, &self.g, id, t, &mut |_| {}, &mut refused);
        let mut want = 0u32;
        if rh.holder.is_none() {
            rh.holder = Some(t);
            assert_eq!(got, Acquired::Held);
        } else {
            assert_eq!(got, Acquired::Queued);
            hold.qid.insert(t, id);
            rh.queue.push(t);
            want += u32::from(rh.make_owner(&mut self.rf));
            if let Err(c) = self.rf.edge(t, rh.node, Kind::Hold) {
                want += u32::from(c);
            }
        }
        assert_eq!(refused, want, "the refusals of an acquire");
        self.refused += refused;
    }

    fn release(&mut self, h: usize) {
        let (hold, rh) = (&mut self.holds[h], &mut self.rholds[h]);
        let me = rh.holder.expect("a holder");
        let mut refused = 0u32;
        let next = hold
            .st
            .release(&mut hold.q, &self.g, me, &mut |_| {}, &mut refused);
        let mut want = 0u32;
        if rh.queue.is_empty() {
            assert_eq!(next, None);
            rh.holder = None;
            rh.end_owner(&mut self.rf);
        } else {
            let f = rh.queue.remove(0);
            assert_eq!(next, Some(f), "the grants are in the order of the queue");
            assert!(hold.q.granted(hold.qid.remove(&f).unwrap()));
            rh.end_owner(&mut self.rf);
            self.rf.cut(f);
            rh.holder = Some(f);
            want += u32::from(rh.make_owner(&mut self.rf));
        }
        assert_eq!(refused, want, "the refusals of a release");
        self.refused += refused;
    }

    fn leave(&mut self, t: Tid, h: usize) {
        let (hold, rh) = (&mut self.holds[h], &mut self.rholds[h]);
        let id = hold.qid.remove(&t).unwrap();
        let mut refused = 0u32;
        assert!(hold
            .st
            .leave(&mut hold.q, &self.g, id, false, &mut |_| {}, &mut refused));
        rh.queue.retain(|&x| x != t);
        self.rf.cut(t);
        let mut want = 0u32;
        if rh.queue.is_empty() {
            rh.end_owner(&mut self.rf);
        } else {
            // (one bounded attempt to make the node's edge to the holder, if the hold has none)
            want += u32::from(rh.make_owner(&mut self.rf));
        }
        assert_eq!(refused, want, "the refusals of a leave");
        self.refused += refused;
    }

    /// The stream is destroyed: the waiters go in batches of two, the node is retired, and a new hold takes its place.
    fn abolish(&mut self, h: usize) {
        let mut gone = vec![];
        loop {
            let mut out = [0 as Tid; 2];
            let hold = &mut self.holds[h];
            let n = hold.st.abolish(&mut hold.q, &self.g, &mut out, &mut |_| {});
            gone.extend_from_slice(&out[..n]);
            if n < out.len() {
                break;
            }
        }
        let rh = self.rholds[h].clone();
        assert_eq!(gone, rh.queue, "abolish returns the waiters in order");
        for &t in &gone {
            self.rf.cut(t);
            let id = self.holds[h].qid[&t];
            assert!(self.holds[h].q.granted(id));
        }
        self.rholds[h].end_owner(&mut self.rf);
        self.rf.base.remove(&rh.node);
        self.g.retire_hold(rh.node);
        self.holds.remove(h);
        self.rholds.remove(h);
        self.new_hold();
    }

    fn call(&mut self, from: Tid, to: Tid) {
        self.calling.insert(from, to);
        let r = donate::donate(&self.g, (from, to), Kind::Call, &mut |_| {});
        let want = self.rf.edge(from, to, Kind::Call);
        assert_eq!(r.is_ok(), want.is_ok(), "call edge {from} -> {to}: {r:?}");
        self.refused += u32::from(r.is_err());
    }

    fn call_end(&mut self, from: Tid) {
        self.calling.remove(&from);
        donate::revoke(&self.g, from, &mut |_| {});
        self.rf.cut(from);
    }

    fn set_base(&mut self, t: Tid, p: Prio) {
        donate::set_base(&self.g, t, p, &mut |_| {});
        self.rf.base.insert(t, p);
    }

    /// The reference **without nodes**, for a run in which nothing was refused: a thread queued on a hold is blocked on its holder, a caller on its target.
    fn nodeless_eff(&self, x: Tid) -> Prio {
        let mut e = self.rf.base[&x];
        for &d in &self.threads {
            let blocked_on = self
                .rholds
                .iter()
                .find(|h| h.queue.contains(&d))
                .and_then(|h| h.holder)
                .or_else(|| self.calling.get(&d).copied());
            if blocked_on == Some(x) {
                e = e.max(self.nodeless_eff(d));
            }
        }
        e
    }

    fn check(&self, ctx: &str) {
        self.g
            .audit()
            .unwrap_or_else(|e| panic!("{ctx}: audit: {e}"));
        let ids: Vec<Tid> = self.rf.base.keys().copied().collect();
        for &x in &ids {
            assert_eq!(
                donate::eff(&self.g, x),
                Some(self.rf.eff(x)),
                "{ctx}: the effective priority of {x:#x}"
            );
            assert_eq!(
                donate::out_of(&self.g, x).map(|o| (o.to, o.kind)),
                self.rf.out.get(&x).copied(),
                "{ctx}: the edge of {x:#x}"
            );
        }
        for (hold, rh) in self.holds.iter().zip(&self.rholds) {
            assert_eq!(hold.st.holder(), rh.holder.unwrap_or(0), "{ctx}: holder");
            assert_eq!(hold.st.owner(), rh.owner.unwrap_or(0), "{ctx}: owner");
            assert_eq!(hold.q.waiting(), rh.queue, "{ctx}: queue");
            hold.st
                .audit(&rh.queue)
                .unwrap_or_else(|e| panic!("{ctx}: hold audit: {e}"));
        }
        if self.refused == 0 {
            for &t in &self.threads {
                assert_eq!(
                    donate::eff(&self.g, t),
                    Some(self.nodeless_eff(t)),
                    "{ctx}: thread {t} against the reference with no nodes"
                );
            }
        }
    }
}

struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }
    fn below(&mut self, n: usize) -> usize {
        (self.next() % n as u64) as usize
    }
}

fn run(seed: u64, threads: usize, holds: usize, steps: usize) {
    let mut rng = Rng(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1);
    let prios: Vec<Prio> = (0..threads).map(|_| 1 + rng.below(30) as Prio).collect();
    let mut w = World::new(&prios, holds);
    for step in 0..steps {
        let ctx = format!("seed {seed} step {step}");
        match rng.below(100) {
            0..=29 => {
                let free: Vec<Tid> = w
                    .threads
                    .iter()
                    .copied()
                    .filter(|&t| !w.blocked(t))
                    .collect();
                if free.is_empty() {
                    continue;
                }
                let t = free[rng.below(free.len())];
                let h = rng.below(w.holds.len());
                if w.rholds[h].holder != Some(t) {
                    w.acquire(t, h);
                }
            }
            30..=49 => {
                let ready: Vec<usize> = (0..w.holds.len())
                    .filter(|&h| w.rholds[h].holder.is_some_and(|t| !w.blocked(t)))
                    .collect();
                if !ready.is_empty() {
                    let h = ready[rng.below(ready.len())];
                    w.release(h);
                }
            }
            50..=59 => {
                let queued: Vec<(Tid, usize)> = (0..w.holds.len())
                    .flat_map(|h| {
                        w.rholds[h]
                            .queue
                            .iter()
                            .map(move |&t| (t, h))
                            .collect::<Vec<_>>()
                    })
                    .collect();
                if !queued.is_empty() {
                    let (t, h) = queued[rng.below(queued.len())];
                    w.leave(t, h);
                }
            }
            60..=79 => {
                let t = w.threads[rng.below(threads)];
                w.set_base(t, 1 + rng.below(40) as Prio);
            }
            80..=89 => {
                let free: Vec<Tid> = w
                    .threads
                    .iter()
                    .copied()
                    .filter(|&t| !w.blocked(t))
                    .collect();
                if free.is_empty() {
                    continue;
                }
                let from = free[rng.below(free.len())];
                let to = w.threads[rng.below(threads)];
                if to != from {
                    w.call(from, to);
                }
            }
            90..=97 => {
                let calling: Vec<Tid> = w.calling.keys().copied().collect();
                if !calling.is_empty() {
                    w.call_end(calling[rng.below(calling.len())]);
                }
            }
            _ => {
                let h = rng.below(w.holds.len());
                w.abolish(h);
            }
        }
        w.check(&ctx);
    }
}

#[test]
fn random_runs_agree_with_the_reference() {
    for seed in 1..=300 {
        run(seed, 6, 3, 250);
    }
}

#[test]
fn many_holds_and_threads_reach_the_depth_limit_and_agree() {
    // (nine threads over five holds make chains of eight edges and more: refusals happen, and the reference refuses the same edges)
    let mut refused = 0;
    for seed in 1..=150 {
        let mut rng = Rng(seed * 7919 + 13);
        let prios: Vec<Prio> = (0..9).map(|_| 1 + rng.below(30) as Prio).collect();
        let mut w = World::new(&prios, 5);
        // a chain: thread i holds hold i, and thread i+1 .. waits on it, then the holders queue on the next hold
        for i in 0..5 {
            w.acquire(i as Tid + 1, i);
        }
        for i in 0..4 {
            // thread i+1 holds hold i, and waits for hold i+1
            w.acquire(i as Tid + 1, i + 1);
            w.check(&format!("seed {seed} chain {i}"));
        }
        w.acquire(6, 0);
        w.check(&format!("seed {seed} tail"));
        assert!(
            w.refused > 0,
            "the chain is eight edges, and a ninth is refused"
        );
        refused += w.refused;
        let ctx = format!("seed {seed}");
        for _ in 0..200 {
            let t = w.threads[rng.below(9)];
            w.set_base(t, 1 + rng.below(40) as Prio);
            w.check(&ctx);
        }
    }
    assert!(refused > 0);
}

// ---- the fixed cases ----

/// Threads: 1 H (holds A), 2 F (first on A), 3 W (second on A, and holds S), 4 X (calls on S). All at 5 but X at 40. Holds: 0 is A, 1 is S.
fn d23(x_prio: Prio) -> World {
    let mut w = World::new(&[5, 5, 5, x_prio], 2);
    w.acquire(1, 0); // H has A
    w.acquire(2, 0); // F queues on A
    w.acquire(3, 1); // W has S (the stream's seek hold)
    w.acquire(3, 0); // W queues on A, second
    w
}

#[test]
fn a_waiter_second_in_line_raised_by_a_donation_raises_the_holder() {
    let mut w = d23(40);
    w.check("setup");
    assert_eq!(donate::eff(&w.g, 1), Some(5));
    // X queues on S, held by W: X -> S -> W -> A -> H
    w.acquire(4, 1);
    w.check("x queued");
    assert_eq!(donate::eff(&w.g, 3), Some(40), "W");
    assert_eq!(donate::eff(&w.g, 1), Some(40), "H runs at X's priority");
    assert_eq!(donate::eff(&w.g, 2), Some(5), "F is not lent to");
    assert_eq!(w.refused, 0);
    // X leaves: everything falls back
    w.leave(4, 1);
    w.check("x left");
    assert_eq!(donate::eff(&w.g, 1), Some(5));
    assert_eq!(donate::eff(&w.g, 3), Some(5));
}

#[test]
fn a_waiter_second_in_line_raised_by_set_base_raises_the_holder() {
    let mut w = d23(5);
    w.set_base(3, 40);
    w.check("w raised");
    assert_eq!(donate::eff(&w.g, 1), Some(40));
    assert_eq!(donate::eff(&w.g, 2), Some(5));
    // W is set back before its turn
    w.set_base(3, 5);
    w.check("w lowered");
    assert_eq!(donate::eff(&w.g, 1), Some(5));
    // a raise to a priority between the two
    w.set_base(3, 20);
    assert_eq!(donate::eff(&w.g, 1), Some(20));
    // H lets go: F has the hold and is lent W's priority; H falls back
    w.release(0);
    w.check("handed over");
    assert_eq!(donate::eff(&w.g, 1), Some(5));
    assert_eq!(donate::eff(&w.g, 2), Some(20));
    // F lets go: W has A, and nobody is lent to
    w.release(0);
    w.check("handed over again");
    assert_eq!(donate::eff(&w.g, 2), Some(5));
    assert_eq!(w.refused, 0);
}

#[test]
fn the_transitive_chain_walks_four_edges_and_lowers_with_a_set_base() {
    let mut w = d23(40);
    w.acquire(4, 1);
    // X -> S -> W -> A -> H: four edges
    let n = |w: &World, i: usize| w.holds[i].st.node();
    assert_eq!(donate::target(&w.g, 4), Some(n(&w, 1)));
    assert_eq!(donate::target(&w.g, n(&w, 1)), Some(3));
    assert_eq!(donate::target(&w.g, 3), Some(n(&w, 0)));
    assert_eq!(donate::target(&w.g, n(&w, 0)), Some(1));
    assert_eq!(donate::eff(&w.g, 1), Some(40));
    // X's own priority changes while it is queued: the holder follows
    w.set_base(4, 12);
    w.check("x lowered");
    assert_eq!(donate::eff(&w.g, 1), Some(12));
    w.set_base(4, 50);
    assert_eq!(donate::eff(&w.g, 1), Some(50));
    // W is set to 60, X to 5: W is the best waiter now, and a `set_base` of W walks W -> A -> H
    w.set_base(3, 60);
    w.set_base(4, 5);
    w.check("w best");
    assert_eq!(donate::eff(&w.g, 1), Some(60));
    w.set_base(3, 5);
    w.check("w lowered");
    assert_eq!(donate::eff(&w.g, 1), Some(5));
}

#[test]
fn a_ring_through_a_hold_is_refused_on_the_waiters_own_edge_and_the_hold_still_lends_for_the_others(
) {
    // H (1) has A and calls W (2): H -> W. W queues on A: A -> H is made first (no cycle yet), then W -> A would close W -> A -> H -> W: refused, counted, and W stays queued.
    let mut w = World::new(&[5, 5, 30, 20], 1);
    w.acquire(1, 0);
    w.call(1, 2);
    w.acquire(2, 0);
    assert_eq!(
        w.refused, 1,
        "the ring is one refusal, returned for the caller to count"
    );
    w.check("ring refused");
    assert_eq!(donate::target(&w.g, 2), None, "W lends nothing");
    assert_eq!(
        donate::target(&w.g, w.holds[0].st.node()),
        Some(1),
        "the hold's own edge survives"
    );
    // Z (3, priority 30) queues on A behind W: it lends through the node to H, and H lends to W
    w.acquire(3, 0);
    w.check("z queued");
    assert_eq!(w.refused, 1);
    assert_eq!(donate::eff(&w.g, 1), Some(30));
    assert_eq!(
        donate::eff(&w.g, 2),
        Some(30),
        "W is lent to by the caller it is called by"
    );
    // the order of grants is the order of queueing: W first, though it lent nothing
    w.call_end(1);
    w.release(0);
    w.check("handed to w");
    assert_eq!(w.holds[0].st.holder(), 2);
}

#[test]
fn a_hold_to_holder_edge_refused_for_depth_is_made_again_at_the_next_acquire() {
    // T1 holds A and is at the foot of a chain of eight call edges: T1 -> T2 -> ... -> T9. A -> T1 would be the ninth edge of a path: refused.
    let mut w = World::new(&[5; 12], 1);
    w.acquire(1, 0);
    for i in 1..=8 {
        w.call(i, i + 1);
    }
    assert_eq!(w.refused, 0);
    w.acquire(10, 0);
    assert_eq!(
        w.refused, 1,
        "hold -> holder refused for depth, and counted"
    );
    w.check("refused");
    assert_eq!(w.holds[0].st.owner(), 0);
    assert_eq!(
        donate::target(&w.g, 10),
        Some(w.holds[0].st.node()),
        "the waiter lends to the node all the same"
    );
    // the chain is cut: the next contended acquire makes the node's edge again
    // (the waiter 10 is below A now, one edge: the path A -> 1 -> ... is one longer than the chain's own)
    w.call_end(7);
    w.set_base(11, 40);
    w.acquire(11, 0);
    w.check("made again");
    assert_eq!(w.refused, 1);
    assert_eq!(w.holds[0].st.owner(), 1);
    assert_eq!(donate::eff(&w.g, 1), Some(40));
    assert_eq!(donate::eff(&w.g, 7), Some(40));
    assert_eq!(donate::eff(&w.g, 8), Some(5));
}

#[test]
fn a_hold_to_holder_edge_refused_at_a_hand_over_is_made_again_at_the_next_acquire() {
    // 1 holds A and is at the foot of a chain of eight calls (1 -> 5 -> ... -> 12), so A -> 1 is refused when 2 queues. 3 queues with a chain of seven below it (13 -> ... -> 19 -> 3):
    // 3 -> A is a path of eight, allowed (A has no edge out), and then A -> (the next holder) would be the ninth: refused again at the hand-over to 2.
    let mut w = World::new(&[5; 20], 1);
    w.acquire(1, 0);
    w.call(1, 5);
    for i in 5..12 {
        w.call(i, i + 1);
    }
    for i in 13..19 {
        w.call(i, i + 1);
    }
    w.call(19, 3);
    w.acquire(2, 0);
    assert_eq!(w.refused, 1, "A -> 1 refused for depth");
    w.acquire(3, 0);
    assert_eq!(w.refused, 2, "A -> 1 is tried again by the contended acquire and refused again; 3 -> A is a path of eight, allowed");
    w.check("two queued");
    w.call_end(1);
    w.release(0);
    assert_eq!(w.holds[0].st.holder(), 2);
    assert_eq!(
        w.holds[0].st.owner(),
        0,
        "A -> 2 would be the ninth edge: refused again, and counted"
    );
    assert_eq!(w.refused, 3);
    w.check("handed over");
    // the chain below 3 is cut; the next contended acquire makes A -> 2
    w.call_end(19);
    w.set_base(4, 33);
    w.acquire(4, 0);
    w.check("made again");
    assert_eq!(w.refused, 3);
    assert_eq!(w.holds[0].st.owner(), 2);
    assert_eq!(donate::eff(&w.g, 2), Some(33));
}

/// One deep chain stops a hold lending to its holder (the edge is refused at the depth), and the next event of the hold tries again: a leave makes the edge once the chain has
/// shrunk, so one deep waiter does not stop the hold lending for everyone behind it.
#[test]
fn a_leave_tries_the_nodes_edge_to_the_holder_again() {
    // threads 1..=7, holds 0..=4. Thread 1 has hold 0 and waits on hold 1, held by 2, which waits on hold 2, held by 3, which waits on hold 3, held by 4, which waits on hold 4,
    // held by 5: eight edges above the holder of hold 0.
    let mut prios = vec![5 as Prio; 7];
    prios[6] = 40;
    let mut w = World::new(&prios, 5);
    for t in 1..=5 {
        w.acquire(t as Tid, t - 1);
    }
    // (thread t has hold t-1 for t = 1..=5; now each waits on the next hold up: thread 1 on hold 1, 2 on hold 2, 3 on hold 3, 4 on hold 4)
    for t in 1..=4 {
        w.acquire(t as Tid, t);
    }
    w.check("the chain");
    let before = w.refused;
    // threads 6 and 7 wait on hold 0: the node's edge to thread 1 would be the ninth of the chain
    w.acquire(6, 0);
    w.acquire(7, 0);
    w.check("two waiters");
    assert!(
        w.refused > before,
        "the node's edge to the holder is refused"
    );
    assert_eq!(donate::eff(&w.g, 1), Some(5), "nobody lends to the holder");
    // thread 5 lets go of hold 4: it goes to thread 4, whose wait ends: the chain above thread 1 is six edges
    w.release(4);
    w.check("the chain shrank");
    assert_eq!(donate::eff(&w.g, 1), Some(5), "no event of hold 0 yet");
    // thread 6 leaves hold 0: thread 7 is the one waiter, and the node's edge to the holder is made now
    w.leave(6, 0);
    w.check("the edge is made at the leave");
    assert_eq!(
        donate::eff(&w.g, 1),
        Some(40),
        "the holder runs at the waiter's priority"
    );
}
