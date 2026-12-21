//! AVR1: a pager's waiters are an index by `(VMO uid, page)` (`kcore::pager`), not a walked list. Two checks on the host:
//!
//! 1. **The model.** 200,000 seeded random `link`, `cancel`, `claim`, `claim_done`, end-range and end-all operations over the index, and over today's
//!    rules (`Reference`: one list in arrival order, every rule a walk) kept here as the oracle. The same requests are claimed in the same order, the same
//!    waiters are ended with the same results, every waiter is ended exactly once, and after every step the tree's balance, parent links and key order, the
//!    rings, the unsent list and the counts are right (`kcore::pager::check`).
//!    One rule differs on purpose: the order of the requests. Today a request handed to the next waiter of its page (its first waiter left) stands where that
//!    waiter stands in the list of every waiter; the index keeps the request where it was in the order the requests were made. The oracle states it as a
//!    `rank`: a request's place in the order, kept across a hand-over.
//! 2. **The steps.** A counter of the distinct records touched by each operation, with 1,000 and 100,000 waiters on distinct pages of 100 VMOs: at most
//!    `4 x log2(n) + 16` for each of 1,000 seeded operations of each kind, and at most 4 for `claim` and `claim_done`.
use kcore::aspace::VmoRef;
use kcore::pager::{self, ArenaWaiters, Waiters, BATCH, REQ_NONE, REQ_SENDING, REQ_UNSENT};

fn vmo(uid: u64) -> VmoRef {
    VmoRef { id: uid, uid }
}

struct Rng(u64);
impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }
    fn below(&mut self, n: u64) -> u64 {
        self.next() % n
    }
}

/// Today's rules, as the oracle: one list in arrival order, every rule a walk.
#[derive(Default)]
struct Reference {
    /// `(id, uid, page, req, rank, result)` in arrival order of the linked ones.
    list: Vec<(usize, u64, u64, u8, u64)>,
    results: std::collections::HashMap<usize, u32>,
    claimed: bool,
    next_rank: u64,
}

impl Reference {
    fn link(&mut self, id: usize, uid: u64, page: u64) -> bool {
        let first = !self.list.iter().any(|e| e.1 == uid && e.2 == page);
        let rank = if first {
            self.next_rank += 1;
            self.next_rank
        } else {
            0
        };
        self.list.push((
            id,
            uid,
            page,
            if first { REQ_UNSENT } else { REQ_NONE },
            rank,
        ));
        first
    }
    fn cancel(&mut self, id: usize) {
        let at = self.list.iter().position(|e| e.0 == id).unwrap();
        let (_, uid, page, req, rank) = self.list.remove(at);
        if req != REQ_NONE {
            if let Some(h) = self.list.iter_mut().find(|e| e.1 == uid && e.2 == page) {
                h.3 = req;
                h.4 = rank;
            }
        }
    }
    fn claim(&mut self) -> Option<(u64, u64)> {
        if self.claimed {
            return None;
        }
        let best = self
            .list
            .iter_mut()
            .filter(|e| e.3 == REQ_UNSENT)
            .min_by_key(|e| e.4)?;
        best.3 = REQ_SENDING;
        self.claimed = true;
        Some((best.1, best.2))
    }
    fn claim_done(&mut self, written: bool) {
        self.claimed = false;
        if let Some(e) = self.list.iter_mut().find(|e| e.3 == REQ_SENDING) {
            e.3 = if written { REQ_NONE } else { REQ_UNSENT };
        }
    }
    fn end(&mut self, keep: &dyn Fn(u64, u64) -> bool, result: u32) -> Vec<usize> {
        let mut ended = vec![];
        self.list.retain(|e| {
            if keep(e.1, e.2) {
                ended.push(e.0);
                false
            } else {
                true
            }
        });
        for &i in &ended {
            self.results.insert(i, result);
        }
        ended
    }
}

fn end_loop(
    w: &mut ArenaWaiters,
    f: &mut dyn FnMut(&mut ArenaWaiters, &mut [pager::Woken; BATCH]) -> usize,
) -> Vec<usize> {
    let mut all = vec![];
    loop {
        let mut out = [pager::Woken::default(); BATCH];
        let before = w.ended.len();
        let n = f(w, &mut out);
        assert_eq!(w.ended.len() - before, n);
        all.extend(w.ended[before..].iter().map(|e| e.0));
        // (the tids copied out are the ended records' own)
        for (k, &(id, _)) in w.ended[before..].iter().enumerate() {
            assert_eq!(out[k].tid, w.recs[id - 1].tid);
        }
        if n < BATCH {
            return all;
        }
    }
}

fn run(seed: u64, steps: usize) {
    let mut rng = Rng(seed);
    let mut w = ArenaWaiters::default();
    let mut r = Reference::default();
    let mut linked: Vec<usize> = vec![];
    let mut claim_out: Option<(u64, u64)> = None;
    let mut tid = 100u64;
    for step in 0..steps {
        match rng.below(100) {
            0..=39 => {
                let (uid, page) = (1 + rng.below(4), rng.below(30));
                tid += 1;
                let id = w.make(tid, vmo(uid), page);
                let carried = pager::link(&mut w, id);
                assert_eq!(carried, r.link(id, uid, page), "step {step}: link");
                linked.push(id);
            }
            40..=54 if !linked.is_empty() => {
                let i = rng.below(linked.len() as u64) as usize;
                let id = linked.swap_remove(i);
                pager::cancel(&mut w, id);
                r.cancel(id);
                assert!(!w.linked(id));
            }
            55..=69 => {
                if claim_out.is_none() {
                    let got = pager::claim(&mut w).map(|(v, p)| (v.uid, p));
                    assert_eq!(got, r.claim(), "step {step}: claim");
                    claim_out = got;
                } else {
                    assert_eq!(pager::claim(&mut w), None, "one claim at a time");
                    assert_eq!(r.claim(), None);
                }
            }
            70..=84 => {
                if let Some((uid, page)) = claim_out.take() {
                    let written = rng.below(3) != 0;
                    pager::claim_done(&mut w, (vmo(uid), page), written);
                    r.claim_done(written);
                }
            }
            85..=97 => {
                let uid = 1 + rng.below(4);
                let (a, b) = (rng.below(30), rng.below(34));
                let (first, end) = (a.min(b), a.max(b));
                let result = 1 + rng.below(3) as u32;
                let want = r.end(&|u, p| u == uid && p >= first && p < end, result);
                let got = end_loop(&mut w, &mut |w, out| {
                    pager::end_pages(w, (uid, first, end), result, out)
                });
                let (mut g, mut e) = (got.clone(), want.clone());
                g.sort_unstable();
                e.sort_unstable();
                assert_eq!(g, e, "step {step}: end_pages");
                linked.retain(|i| !want.contains(i));
                for i in &want {
                    assert_eq!(w.result(*i), result);
                }
            }
            _ => {
                let want = r.end(&|_, _| true, 7);
                let got = end_loop(&mut w, &mut |w, out| pager::end_all(w, 7, out));
                let (mut g, mut e) = (got, want.clone());
                g.sort_unstable();
                e.sort_unstable();
                assert_eq!(g, e, "step {step}: end_all");
                linked.clear();
            }
        }
        if let Err(e) = pager::check(&w) {
            panic!("seed {seed:#x} step {step}: {e}");
        }
        assert_eq!(pager::count(&w), r.list.len(), "step {step}: count");
        let pages: std::collections::HashSet<_> = r.list.iter().map(|e| (e.1, e.2)).collect();
        assert_eq!(pager::pending_pages(&w), pages.len(), "step {step}: pages");
        assert_eq!(
            pager::has_unsent(&w),
            r.list.iter().any(|e| e.3 == REQ_UNSENT),
            "step {step}: has_unsent"
        );
        // (the request of every page: the model's entry against the oracle's first waiter of the page)
        if step % 7 == 0 {
            for &(_, uid, page, _, _) in &r.list {
                let first = r.list.iter().find(|e| e.1 == uid && e.2 == page).unwrap();
                let e = linked_entry(&w, uid, page);
                assert_eq!(
                    w.get(e, pager::Field::Req),
                    usize::from(first.3),
                    "step {step}: request of {uid}/{page}"
                );
            }
        }
    }
    // (every record ended or cancelled exactly once, never twice)
    let mut seen = std::collections::HashSet::new();
    for &(id, _) in &w.ended {
        assert!(seen.insert(id), "record {id} ended twice");
    }
    for id in 1..=w.recs.len() {
        let l = w.linked(id);
        let e = seen.contains(&id);
        assert!(!(l && e), "record {id} linked and ended");
    }
}

/// The entry of `(uid, page)` by a walk of the model's arena (the test's own look; not the index's).
fn linked_entry(w: &ArenaWaiters, uid: u64, page: u64) -> usize {
    (1..=w.recs.len())
        .find(|&i| {
            let r = &w.recs[i - 1];
            r.linked
                && r.vmo.uid == uid
                && r.page == page
                && r.words[pager::Field::InTree as usize] == 1
        })
        .expect("an entry for a linked page")
}

#[test]
fn the_index_follows_todays_rules_over_200000_random_steps() {
    for seed in [
        0x9E37_79B9_7F4A_7C15u64,
        0xD1B5_4A32_D192_ED03,
        0x2545_F491_4F6C_DD1D,
        0xA076_1D64_78BD_642F,
    ]
    .into_iter()
    {
        run(seed, 50_000);
    }
}

/// Build `n` waiters on distinct pages of 100 VMOs: `(arena, ids)`.
fn build(n: usize) -> (ArenaWaiters, Vec<usize>) {
    let mut w = ArenaWaiters::default();
    let mut ids = vec![];
    let per = (n / 100) as u64;
    // (an order that is not sorted: the tree is balanced by its own rules, not by the input's order)
    let mut order: Vec<usize> = (0..n).collect();
    let mut rng = Rng(0x1234_5678_9ABC_DEF1);
    for i in (1..order.len()).rev() {
        order.swap(i, rng.below(i as u64 + 1) as usize);
    }
    for &k in &order {
        let (uid, page) = (1 + (k as u64 / per), k as u64 % per);
        let id = w.make(1000 + k as u64, vmo(uid), page);
        pager::link(&mut w, id);
        ids.push(id);
    }
    (w, ids)
}

fn steps_at(n: usize) -> (usize, usize, usize, usize, usize) {
    let (mut w, ids) = build(n);
    pager::check(&w).unwrap();
    let bound = 4 * (n as f64).log2().ceil() as usize + 16;
    let mut rng = Rng(77);
    let (mut link_max, mut cancel_max, mut end_max, mut claim_max, mut done_max) = (0, 0, 0, 0, 0);
    let per = (n / 100) as u64;
    let mut live: Vec<usize> = ids;
    for i in 0..1000 {
        // cancel: a random linked waiter
        let k = rng.below(live.len() as u64) as usize;
        let id = live.swap_remove(k);
        w.begin_op();
        pager::cancel(&mut w, id);
        cancel_max = cancel_max.max(w.visits());
        // link: a new waiter on a fresh page of a random VMO
        let id = w.make(9000 + i, vmo(1 + rng.below(100)), per + 1 + i);
        w.begin_op();
        pager::link(&mut w, id);
        link_max = link_max.max(w.visits());
        live.push(id);
        // end: one random page (it may be empty)
        let (uid, page) = (1 + rng.below(100), rng.below(per));
        w.begin_op();
        let mut out = [pager::Woken::default(); BATCH];
        let got = pager::end_pages(&mut w, (uid, page, page + 1), 1, &mut out);
        end_max = end_max.max(w.visits());
        if got > 0 {
            let ended = w.ended.last().unwrap().0;
            live.retain(|&x| x != ended);
        }
        // claim and claim_done
        w.begin_op();
        let c = pager::claim(&mut w);
        claim_max = claim_max.max(w.visits());
        assert!(c.is_some(), "an unsent request is left");
        w.begin_op();
        pager::claim_done(&mut w, (c.unwrap().0, c.unwrap().1), i % 2 == 0);
        done_max = done_max.max(w.visits());
        assert!(
            cancel_max <= bound && link_max <= bound && end_max <= bound,
            "n {n}: cancel {cancel_max}, link {link_max}, end {end_max} against {bound}"
        );
    }
    pager::check(&w).unwrap();
    (link_max, cancel_max, end_max, claim_max, done_max)
}

#[test]
fn every_operation_touches_log_n_records_at_1000_and_100000_waiters() {
    for n in [1_000usize, 100_000] {
        let bound = 4 * (n as f64).log2().ceil() as usize + 16;
        let (l, c, e, cl, d) = steps_at(n);
        eprintln!(
            "n {n}: bound {bound}: link {l}, cancel {c}, end {e}, claim {cl}, claim_done {d}"
        );
        assert!(l <= bound && c <= bound && e <= bound);
        assert!(cl <= 4 && d <= 4, "claim {cl}, claim_done {d}");
    }
}

#[test]
fn a_page_with_many_waiters_costs_the_same_to_join_and_to_leave() {
    // (a ring of 50,000 waiters of one page: joining and leaving any of them is a constant number of records)
    let mut w = ArenaWaiters::default();
    let mut ids = vec![];
    for k in 0..50_000u64 {
        let id = w.make(k + 1, vmo(5), 3);
        w.begin_op();
        pager::link(&mut w, id);
        assert!(w.visits() <= 5, "join touched {}", w.visits());
        ids.push(id);
    }
    pager::check(&w).unwrap();
    for &i in [7usize, 0, 49_999, 25_000].iter() {
        w.begin_op();
        pager::cancel(&mut w, ids[i]);
        assert!(w.visits() <= 5, "leave touched {}", w.visits());
    }
    // (the entry left: the next waiter holds the request, which is still unsent)
    assert!(pager::has_unsent(&w));
    pager::check(&w).unwrap();
    let mut out = [pager::Woken::default(); BATCH];
    let mut n = 0;
    loop {
        let k = pager::end_pages(&mut w, (5, 0, 10), 1, &mut out);
        n += k;
        if k < BATCH {
            break;
        }
    }
    assert_eq!(n, 50_000 - 4);
    assert_eq!(pager::count(&w), 0);
    pager::check(&w).unwrap();
    let _ = REQ_SENDING;
}

/// AVR1: a flusher turned away while the claim is held makes the holder's `claim_done` say so, once (a reader's flush that came for room the holder's last try
/// had been refused for is not lost); a flusher that finds the claim free, or no request, says nothing.
#[test]
fn a_flusher_turned_away_is_told_to_the_holder_once() {
    use kcore::aspace::VmoRef;
    use kcore::pager::ArenaWaiters;
    let v = VmoRef { id: 7, uid: 7 };
    let mut w = ArenaWaiters::default();
    let a = w.make(1, v, 0);
    kcore::pager::link(&mut w, a);
    assert_eq!(kcore::pager::claim(&mut w), Some((v, 0)));
    assert_eq!(kcore::pager::claim(&mut w), None, "held");
    assert!(
        kcore::pager::claim_done(&mut w, (v, 0), false),
        "the holder is told"
    );
    assert_eq!(kcore::pager::claim(&mut w), Some((v, 0)), "unsent again");
    assert!(
        !kcore::pager::claim_done(&mut w, (v, 0), true),
        "nobody was turned away, and the flag is taken once"
    );
}

/// STR2: a wait for a grant is keyed `(uid, GRANT_KEY + page)` in the pager's one index, so it never shares a key with a wait for the page of the same number: each carries its own request
/// (sent once, in the order made), a supply of the pages does not end a grant wait, a grant does not end a wait for a page, and a range of grant keys ends only grant waits.
/// Mutation check: make the grant wait's key the bare page: the second `link` joins the first's ring (no request of its own), and this test fails.
#[test]
fn a_wait_for_a_grant_and_a_wait_for_a_page_never_share_a_key() {
    use kcore::aspace::VmoRef;
    use kcore::pager::{ArenaWaiters, GRANT_KEY};
    let v = VmoRef { id: 7, uid: 7 };
    let mut w = ArenaWaiters::default();
    let read = w.make(1, v, 3);
    let grant = w.make(2, v, GRANT_KEY + 3);
    let grant2 = w.make(3, v, GRANT_KEY + 3);
    assert!(
        pager::link(&mut w, read),
        "the first waiter of the page carries its request"
    );
    assert!(
        pager::link(&mut w, grant),
        "the grant wait is the first of its own key and carries a request of its own"
    );
    assert!(
        !pager::link(&mut w, grant2),
        "a second writer for the same grant joins the first's ring"
    );
    pager::check(&w).unwrap();
    assert_eq!(pager::pending_pages(&w), 2, "two requests are owed");
    // (the requests go out first come first: the page's, then the grant's)
    assert_eq!(pager::claim(&mut w), Some((v, 3)));
    assert!(!pager::claim_done(&mut w, (v, 3), true));
    assert_eq!(pager::claim(&mut w), Some((v, GRANT_KEY + 3)));
    assert!(!pager::claim_done(&mut w, (v, GRANT_KEY + 3), true));
    // (a supply of pages 0..1000 ends the page wait only)
    let mut out = [pager::Woken::default(); BATCH];
    assert_eq!(pager::end_pages(&mut w, (7, 0, 1000), 1, &mut out), 1);
    assert_ne!(w.result(read), 0);
    assert_eq!(w.result(grant), 0, "a supply does not end a grant wait");
    assert_eq!(w.result(grant2), 0);
    // (a grant that covers the pages below 5 ends both writers' waits, and no page wait: there is none left to see it)
    let again = w.make(4, v, 3);
    pager::link(&mut w, again);
    assert_eq!(
        pager::end_pages(&mut w, (7, GRANT_KEY, GRANT_KEY + 5), 1, &mut out),
        2
    );
    assert_ne!(w.result(grant), 0);
    assert_ne!(w.result(grant2), 0);
    assert_eq!(w.result(again), 0, "a grant does not end a wait for a page");
    pager::check(&w).unwrap();
}
