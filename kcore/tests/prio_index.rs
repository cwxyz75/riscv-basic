//! T339: "the first queued thread this hart may take" costs what its answer costs, not the length of the level.
//! `PrioQueues::top_for` keeps a level's movable threads apart from its pinned ones (by the hart they are pinned to), so a pull, a push or a placement
//! does not walk past threads pinned elsewhere with the source hart's run-queue lock held. The model is the old scan over a plain list.
use kcore::sched2::{PrioQueues, Sel};
use std::cell::Cell;

struct Rng(u64);
impl Rng {
    fn next(&mut self, n: u64) -> u64 {
        self.0 = self
            .0
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        (self.0 >> 33) % n
    }
}

/// The reference: queued threads in queue order (level, then arrival), with their level and affinity.
#[derive(Default)]
struct Model {
    order: Vec<(u64, u8, Option<u16>)>, // (tid, level, affinity), oldest first within a level (a front push goes first)
}

impl Model {
    fn top(&self, levels: u64, sel: Sel, skip: &dyn Fn(u64) -> bool) -> Option<(u64, u8)> {
        let mut best: Option<(u64, u8)> = None;
        for &(t, p, a) in &self.order {
            if levels & (1 << p) == 0 || !sel.admits(a) || skip(t) {
                continue;
            }
            if best.is_none_or(|(_, bp)| p > bp) {
                best = Some((t, p));
            }
        }
        best
    }
}

#[test]
fn top_for_agrees_with_the_scan_over_random_queues() {
    for seed in 0..60u64 {
        let mut rng = Rng(seed + 7);
        let mut q = PrioQueues::new();
        let mut m = Model::default();
        let mut next = 1u64;
        for _ in 0..600 {
            match rng.next(6) {
                0..=2 => {
                    let (p, a) = (
                        rng.next(8) as u8,
                        if rng.next(3) == 0 {
                            None
                        } else {
                            Some(rng.next(4) as u16)
                        },
                    );
                    let t = next;
                    next += 1;
                    if rng.next(4) == 0 {
                        q.push_front_for(p, t, a);
                        m.order.insert(
                            m.order
                                .iter()
                                .position(|e| e.1 == p)
                                .unwrap_or(m.order.len()),
                            (t, p, a),
                        );
                    } else {
                        q.push_back_for(p, t, a);
                        m.order.push((t, p, a));
                    }
                }
                3 => {
                    if let Some(&(t, _, _)) =
                        m.order.get(rng.next(m.order.len().max(1) as u64) as usize)
                    {
                        assert!(q.remove(t));
                        m.order.retain(|e| e.0 != t);
                    }
                }
                4 => {
                    let got = q.pop_best();
                    let want = m
                        .order
                        .iter()
                        .map(|e| e.1)
                        .max()
                        .and_then(|bp| m.order.iter().position(|e| e.1 == bp))
                        .map(|i| m.order.remove(i).0);
                    assert_eq!(got, want, "seed {seed}: pop_best");
                }
                _ => {}
            }
            // every selection, with a random transit set, over a random level mask
            let transit: Vec<u64> = m.order.iter().take(3).map(|e| e.0).collect();
            let skip = |t: u64| transit.contains(&t);
            let levels = if rng.next(2) == 0 { !0 } else { rng.next(256) };
            for sel in [
                Sel::Any,
                Sel::Movable,
                Sel::For(0),
                Sel::For(1),
                Sel::For(3),
            ] {
                let got = q.top_for(levels, sel, &skip);
                let want = m.top(levels, sel, &skip);
                // (the same level; within it the oldest admitted thread: the model's first at that level)
                assert_eq!(
                    got.map(|g| g.1),
                    want.map(|w| w.1),
                    "seed {seed}: level of {sel:?}"
                );
                if let (Some((g, p)), Some(_)) = (got, want) {
                    let first = m
                        .order
                        .iter()
                        .find(|e| e.1 == p && sel.admits(e.2) && !skip(e.0))
                        .map(|e| e.0);
                    assert_eq!(Some(g), first, "seed {seed}: the thread of {sel:?}");
                }
            }
        }
    }
}

/// The acceptance check: a pull from a level of N threads pinned to other harts asks about O(1) threads whatever N is (the threads in transit only);
/// the old scan asks about all N. A level of N movable threads with the first few in transit asks about the few.
#[test]
fn a_level_of_threads_pinned_elsewhere_costs_nothing_to_look_at() {
    let mut asked = Vec::new();
    for n in [10u64, 1_000, 30_000] {
        let mut q = PrioQueues::new();
        for t in 1..=n {
            q.push_back_for(5, t, Some(1 + (t % 3) as u16)); // pinned to harts 1 to 3
        }
        let calls = Cell::new(0u64);
        let skip = |_t: u64| {
            calls.set(calls.get() + 1);
            false
        };
        // hart 0 pulls: nothing in the level may move to it
        assert_eq!(q.top_for(!0, Sel::For(0), &skip), None);
        assert_eq!(calls.get(), 0, "n = {n}: no thread is asked about");
        // hart 2 pulls: its own pinned threads are admitted, and the first is the answer after one question
        calls.set(0);
        let got = q.top_for(!0, Sel::For(2), &skip);
        assert!(got.is_some());
        assert_eq!(
            calls.get(),
            1,
            "n = {n}: one question for the first thread of its own"
        );
        // a thread in transit is refused: asked and passed over, a handful at most
        calls.set(0);
        let in_transit = [2u64, 5, 8];
        let skip2 = |t: u64| {
            calls.set(calls.get() + 1);
            in_transit.contains(&t)
        };
        let got = q.top_for(!0, Sel::For(2), &skip2);
        assert!(got.is_some_and(|(t, _)| !in_transit.contains(&t)));
        assert!(calls.get() <= 4, "n = {n}: {} questions", calls.get());
        asked.push(calls.get());
        // the threads looked at (not only the ones asked of `skip`): flat in n
        let steps = Cell::new(0u64);
        let _ = q.top_for_counted(!0, Sel::For(0), &|_| false, &steps);
        assert_eq!(
            steps.get(),
            0,
            "n = {n}: hart 0 looks at no thread pinned elsewhere"
        );
        steps.set(0);
        let _ = q.top_for_counted(!0, Sel::For(2), &|t| in_transit.contains(&t), &steps);
        assert!(
            steps.get() <= 4,
            "n = {n}: {} threads looked at",
            steps.get()
        );
        // the negative control: the scan asks the predicate of every thread of the level (hart 0 may take none of them)
        let scanned = Cell::new(0u64);
        let none = q.top_where_in(!0, &|_t| {
            scanned.set(scanned.get() + 1);
            false
        });
        assert_eq!(none, None);
        assert_eq!(
            scanned.get(),
            n,
            "the scan reads the whole level: the counter works"
        );
    }
    assert!(
        asked.windows(2).all(|w| w[0] == w[1]),
        "the cost does not grow with the level: {asked:?}"
    );
}
