//! STR10 (the acceptance line on the fifth word of a GRANT request; STR26 item 5; OD451): the word says fault only for the first waiter's own fault, and a call that
//! joins a key a fault made makes the server see a second request with 0, so that a server that leaves a fault's request while it makes room never leaves the one
//! a kernel call waits on. Over `kcore::pager`'s index (`link`, `claim`, `claim_done`, `cancel`), with fault and call records (`ArenaWaiters::make_fault`).
//!
//! 1. Scenarios: a stream write joins a fault-made key (before the request is written, while it is being written, after it was written): the server sees a
//!    request with 0 at the end, in each. Faults joining faults write nothing again. A call that made the key and a fault that joins: one request, 0.
//! 2. The model: 100,000 seeded random steps; the server's last word per key is recorded at each write, and at every quiescent point (nothing unsent, no claim
//!    held) the last word of every key with a linked call is 0. Negative control: `fault-pager-no-resend` must FAIL.
use kcore::aspace::VmoRef;
use kcore::pager::{self, ArenaWaiters};
use std::collections::HashMap;

fn vmo(uid: u64) -> VmoRef {
    VmoRef { id: uid, uid }
}

/// A server's view: claim the next request and say its fifth word; `None` when nothing is unsent.
fn write_next(w: &mut ArenaWaiters, written: bool) -> Option<((u64, u64), bool)> {
    let (v, page) = pager::claim(w)?;
    let fault = pager::sending_fault(w);
    pager::claim_done(w, (v, page), written);
    Some(((v.uid, page), fault))
}

fn drain(w: &mut ArenaWaiters) -> Vec<((u64, u64), bool)> {
    let mut out = vec![];
    while let Some(r) = write_next(w, true) {
        out.push(r);
    }
    out
}

#[test]
fn a_fault_made_key_is_written_with_1_and_a_call_that_joins_it_makes_a_second_request_with_0() {
    let mut w = ArenaWaiters::default();
    let f = w.make_fault(1, vmo(1), 64);
    assert!(pager::link(&mut w, f));
    // (the request is written: the word is 1)
    assert_eq!(drain(&mut w), vec![((1, 64), true)]);
    // (a stream write joins the key: it sends nothing of its own, and the server sees a second request, with 0)
    let c = w.make(2, vmo(1), 64);
    assert!(!pager::link(&mut w, c));
    assert!(pager::has_unsent(&w));
    assert_eq!(drain(&mut w), vec![((1, 64), false)]);
    // (a third waiter of either kind writes nothing)
    let f2 = w.make_fault(3, vmo(1), 64);
    assert!(!pager::link(&mut w, f2));
    let c2 = w.make(4, vmo(1), 64);
    assert!(!pager::link(&mut w, c2));
    assert!(!pager::has_unsent(&w));
    pager::check(&w).unwrap();
}

#[test]
fn a_call_that_joins_before_the_request_is_written_makes_it_0() {
    let mut w = ArenaWaiters::default();
    let f = w.make_fault(1, vmo(1), 8);
    pager::link(&mut w, f);
    let c = w.make(2, vmo(1), 8);
    pager::link(&mut w, c);
    assert_eq!(drain(&mut w), vec![((1, 8), false)], "one request, with 0");
}

#[test]
fn a_call_that_joins_while_the_request_is_being_written_makes_a_second_with_0() {
    let mut w = ArenaWaiters::default();
    let f = w.make_fault(1, vmo(1), 8);
    pager::link(&mut w, f);
    let (v, page) = pager::claim(&mut w).unwrap();
    assert!(pager::sending_fault(&w), "the word being written is 1");
    let c = w.make(2, vmo(1), 8);
    pager::link(&mut w, c);
    // (the flusher is told to look again, and finds the request unsent)
    assert!(pager::claim_done(&mut w, (v, page), true));
    assert_eq!(drain(&mut w), vec![((1, 8), false)]);
}

#[test]
fn a_request_that_was_not_written_is_written_once_with_0_when_a_call_joined() {
    let mut w = ArenaWaiters::default();
    let f = w.make_fault(1, vmo(1), 8);
    pager::link(&mut w, f);
    assert_eq!(write_next(&mut w, false), Some(((1, 8), true)));
    let c = w.make(2, vmo(1), 8);
    pager::link(&mut w, c);
    assert_eq!(drain(&mut w), vec![((1, 8), false)]);
}

#[test]
fn faults_that_join_a_fault_and_a_fault_that_joins_a_call_write_nothing_again() {
    let mut w = ArenaWaiters::default();
    let f = w.make_fault(1, vmo(1), 1);
    pager::link(&mut w, f);
    assert_eq!(drain(&mut w), vec![((1, 1), true)]);
    let f2 = w.make_fault(2, vmo(1), 1);
    pager::link(&mut w, f2);
    assert!(!pager::has_unsent(&w));
    // (a key a call made)
    let c = w.make(3, vmo(1), 2);
    pager::link(&mut w, c);
    assert_eq!(drain(&mut w), vec![((1, 2), false)]);
    let f3 = w.make_fault(4, vmo(1), 2);
    pager::link(&mut w, f3);
    assert!(!pager::has_unsent(&w));
}

#[test]
fn when_the_first_waiter_leaves_the_next_one_decides_the_word() {
    let mut w = ArenaWaiters::default();
    // (a fault, then a fault: the first leaves before the request is written; the word is the second's: a fault's)
    let a = w.make_fault(1, vmo(1), 5);
    let b = w.make_fault(2, vmo(1), 5);
    pager::link(&mut w, a);
    pager::link(&mut w, b);
    pager::cancel(&mut w, a);
    assert_eq!(drain(&mut w), vec![((1, 5), true)]);
    // (a fault, then a call: the fault leaves, the call is the entry now: its word is 0, also for a request written already)
    let a = w.make_fault(3, vmo(1), 6);
    let b = w.make(4, vmo(1), 6);
    pager::link(&mut w, a);
    pager::link(&mut w, b);
    pager::cancel(&mut w, a);
    assert_eq!(drain(&mut w), vec![((1, 6), false)]);
    pager::check(&w).unwrap();
}

/// T394 (round 4, B1): a waiter that gives up says whether it was the **last waiter of its key**: the notice that a fault's wait ended is posted only then. A joined waiter that leaves, the entry that leaves while
/// another waiter of the key stays, and the entry or the ring's last member that leaves alone, in every order; a waiter of another key is no other waiter of this one.
#[test]
fn a_leaving_waiter_says_whether_it_was_the_last_of_its_key() {
    let mut w = ArenaWaiters::default();
    let (a, b, c) = (
        w.make_fault(1, vmo(1), 5),
        w.make_fault(2, vmo(1), 5),
        w.make(3, vmo(1), 5),
    );
    let other = w.make_fault(4, vmo(1), 6);
    for id in [a, b, c, other] {
        pager::link(&mut w, id);
    }
    // (the entry leaves with two others on its key; a ring member leaves with one left; the last one leaves alone; the other key's waiter is alone)
    assert!(!pager::cancel(&mut w, a), "the entry, two others stay");
    assert!(!pager::cancel(&mut w, c), "a member, one stays");
    assert!(pager::cancel(&mut w, b), "the last of the key");
    assert!(pager::cancel(&mut w, other), "alone on its own key");
    // (the other order: the members leave first)
    let (a, b) = (w.make_fault(5, vmo(1), 7), w.make_fault(6, vmo(1), 7));
    pager::link(&mut w, a);
    pager::link(&mut w, b);
    assert!(!pager::cancel(&mut w, b), "a member, the entry stays");
    assert!(pager::cancel(&mut w, a), "the entry, alone now");
    pager::check(&w).unwrap();
}

/// The model: 4 seeds of 100,000 steps over 4 keys, so that every key is born, written, joined, handed over, cancelled, ended by `end_pages` or `end_all` and born again many times. The server's
/// claim and its `claim_done` are two steps (a join, a cancel or an end can come between: "being written"). At every quiescent point the server's last word for every key a call waits on is 0, and
/// a key's entry has been written at most twice in its life (a fault's word, and a call's second one).
#[test]
fn the_last_word_of_every_key_a_call_waits_on_is_0_over_400000_random_steps() {
    use std::collections::HashSet;
    let (mut steps_with_join_while_sending, mut resends, mut births) = (0u64, 0u64, 0u64);
    for seed in [
        0x9E37_79B9_7F4A_7C15u64,
        0xD1B5_4A32_D192_ED03,
        0x2545_F491_4F6C_DD1D,
        0xA076_1D64_78BD_642F,
    ] {
        let mut s = seed;
        let mut next = move |n: u64| {
            s ^= s << 13;
            s ^= s >> 7;
            s ^= s << 17;
            s % n
        };
        let mut w = ArenaWaiters::default();
        // (id, is a fault, key)
        let mut linked: Vec<(usize, bool, (u64, u64))> = vec![];
        let mut last: HashMap<(u64, u64), bool> = HashMap::new();
        let mut writes: HashMap<(u64, u64), u32> = HashMap::new();
        // (calls that waited on each live key, in its life: the bound of the writes it sees)
        let mut calls_seen: HashMap<(u64, u64), u32> = HashMap::new();
        // the claim the server holds: (vmo, page, the word it is writing)
        let mut held: Option<(VmoRef, u64, bool)> = None;
        // (the key of the claim in flight was emptied meanwhile: its entry is gone, and a key born again is another entry's)
        let mut held_dead = false;
        let mut tid = 0u64;
        let mut log: Vec<String> = vec![];
        let mut refused: HashSet<(u64, u64)> = HashSet::new();
        let keys = [(1u64, 0u64), (1, 1), (2, 0), (2, 1)];
        for step in 0..100_000 {
            match next(100) {
                0..=29 => {
                    let key = keys[next(4) as usize];
                    let fault = next(2) == 0;
                    tid += 1;
                    let id = if fault {
                        w.make_fault(tid, vmo(key.0), key.1)
                    } else {
                        w.make(tid, vmo(key.0), key.1)
                    };
                    if !linked.iter().any(|l| l.2 == key && w.linked(l.0)) {
                        births += 1;
                    }
                    if held.is_some_and(|h| (h.0.uid, h.1) == key && h.2) && !fault {
                        steps_with_join_while_sending += 1;
                    }
                    if !fault {
                        refused.remove(&key);
                        *calls_seen.entry(key).or_default() += 1;
                    }
                    pager::link(&mut w, id);
                    log.push(format!("{step} link {id} {key:?} fault={fault}"));
                    linked.push((id, fault, key));
                }
                30..=54 if !linked.is_empty() => {
                    let i = next(linked.len() as u64) as usize;
                    let (id, _, _) = linked.swap_remove(i);
                    pager::cancel(&mut w, id);
                    log.push(format!("{step} cancel {id}"));
                }
                55..=66 if held.is_none() => {
                    if let Some((v, page)) = pager::claim(&mut w) {
                        held = Some((v, page, pager::sending_fault(&w)));
                        held_dead = false;
                        log.push(format!(
                            "{step} claim {:?} word={}",
                            (v.uid, page),
                            held.unwrap().2
                        ));
                    }
                }
                67..=84 => {
                    if let Some((v, page, word)) = held.take() {
                        let written = next(4) != 0;
                        let call_waits = linked
                            .iter()
                            .any(|l| l.2 == (v.uid, page) && !l.1 && w.linked(l.0));
                        let again = pager::claim_done(&mut w, (v, page), written);
                        log.push(format!(
                            "{step} done {:?} written={written} again={again}",
                            (v.uid, page)
                        ));
                        // (a request whose key was emptied while it was being written reaches the server all the same, for nobody: not counted)
                        let alive = !held_dead;
                        if written && alive {
                            last.insert((v.uid, page), word);
                            *writes.entry((v.uid, page)).or_default() += 1;
                        }
                        // (a request written with 0 is also written again, with 1, when a refusal for the budget ended its calls and left faults: `ASK_AGAIN`)
                        // (the answer of `claim_done`: the request is written again whenever a fault's word was written and a call waits on the key; also, harmlessly, when the call that joined has
                        // left since, the flag being the entry's and not the call's: the server then answers a request with 0 for a key only faults wait on)
                        assert!(
                            (!again || (word && written && alive) || (!word && written && alive))
                                && (again || !(word && written && alive && call_waits)),
                            "seed {seed:#x} step {step}: claim_done said {again} (word {word}, written {written}, alive {alive}, call waits {call_waits})\n{}",
                            log[log.len().saturating_sub(40)..].join("\n")
                        );
                    }
                }
                85..=91 => {
                    let key = keys[next(4) as usize];
                    let mut out = [pager::Woken::default(); pager::BATCH];
                    while pager::end_pages(&mut w, (key.0, key.1, key.1 + 1), 1, &mut out)
                        == pager::BATCH
                    {}
                }
                94..=96 => {
                    // (a refusal for the server's budget over one or two pages: no fault is ended by it, whatever the passes)
                    let key = keys[next(4) as usize];
                    let end = key.1 + 1 + next(2);
                    let faults: Vec<usize> = linked
                        .iter()
                        .filter(|l| {
                            l.1 && w.linked(l.0)
                                && l.2 .0 == key.0
                                && l.2 .1 >= key.1
                                && l.2 .1 < end
                        })
                        .map(|l| l.0)
                        .collect();
                    loop {
                        let mut out = [pager::Woken::default(); pager::BATCH];
                        let (_, more) =
                            pager::end_calls_pages(&mut w, (key.0, key.1, end), 22, &mut out);
                        if !more {
                            break;
                        }
                    }
                    for f in faults {
                        assert!(
                            w.linked(f) && w.result(f) == 0,
                            "seed {seed:#x} step {step}: a refusal for the budget ended fault {f}\n{}",
                            log[log.len().saturating_sub(40)..].join("\n")
                        );
                    }
                    log.push(format!("{step} end_calls {key:?}..{end}"));
                    for k in keys
                        .iter()
                        .filter(|k| k.0 == key.0 && k.1 >= key.1 && k.1 < end)
                    {
                        let f = linked.iter().any(|l| l.2 == *k && l.1 && w.linked(l.0));
                        let c = linked.iter().any(|l| l.2 == *k && !l.1 && w.linked(l.0));
                        assert!(!c, "a call left after end_calls");
                        if f {
                            refused.insert(*k);
                        }
                    }
                }
                92..=93 => {
                    let mut out = [pager::Woken::default(); pager::BATCH];
                    while pager::end_all(&mut w, 1, &mut out) == pager::BATCH {}
                }
                97 => {
                    // (a full batch: more calls than one hold of `end_calls_pages` ends, on one key, with a fault that joins in the middle; then the refusal, looped as the caller does)
                    let key = keys[next(4) as usize];
                    let n = pager::BATCH as u64 + 2 + next(8);
                    let fault_at = next(n);
                    for i in 0..n {
                        let fault = i == fault_at;
                        tid += 1;
                        let id = if fault {
                            w.make_fault(tid, vmo(key.0), key.1)
                        } else {
                            w.make(tid, vmo(key.0), key.1)
                        };
                        if !linked.iter().any(|l| l.2 == key && w.linked(l.0)) {
                            births += 1;
                        }
                        if !fault {
                            refused.remove(&key);
                            *calls_seen.entry(key).or_default() += 1;
                        }
                        pager::link(&mut w, id);
                        linked.push((id, fault, key));
                    }
                    log.push(format!("{step} link {n} on {key:?}, a fault at {fault_at}"));
                    let mut rounds = 0;
                    loop {
                        let mut out = [pager::Woken::default(); pager::BATCH];
                        let (_, more) =
                            pager::end_calls_pages(&mut w, (key.0, key.1, key.1 + 1), 22, &mut out);
                        rounds += 1;
                        if !more {
                            break;
                        }
                    }
                    assert!(
                        rounds >= 2,
                        "{n} calls fill a batch and the caller is told to go on"
                    );
                    assert!(
                        !linked.iter().any(|l| l.2 == key && !l.1 && w.linked(l.0)),
                        "seed {seed:#x} step {step}: a call is left after the last batch\n{}",
                        log[log.len().saturating_sub(40)..].join("\n")
                    );
                    if linked.iter().any(|l| l.2 == key && l.1 && w.linked(l.0)) {
                        refused.insert(key);
                    }
                }
                _ => {
                    // (a quiescent point: the claim is finished, everything unsent is written; then the check)
                    if let Some((v, page, word)) = held.take() {
                        pager::claim_done(&mut w, (v, page), true);
                        if !held_dead {
                            last.insert((v.uid, page), word);
                            *writes.entry((v.uid, page)).or_default() += 1;
                            resends += u64::from(writes[&(v.uid, page)] == 2);
                        }
                    }
                    while let Some((k, fault)) = write_next(&mut w, true) {
                        last.insert(k, fault);
                        *writes.entry(k).or_default() += 1;
                        resends += u64::from(writes[&k] == 2);
                    }
                    for k in &refused {
                        assert_eq!(last.get(k), Some(&true), "seed {seed:#x} step {step}: refused fault-only key {k:?} last word not 1\n{}", log[log.len().saturating_sub(60)..].join("\n"));
                    }
                    for &(id, fault, key) in &linked {
                        if w.linked(id) && !fault {
                            assert_eq!(
                                last.get(&key),
                                Some(&false),
                                "seed {seed:#x} step {step}: a call waits on {key:?} and the server's last word is not 0"
                            );
                        }
                    }
                }
            }
            linked.retain(|l| w.linked(l.0));
            // (a key nobody waits on is dead: what the server was told of it is forgotten, and its entry's life starts again)
            let live: HashSet<(u64, u64)> = linked.iter().map(|l| l.2).collect();
            if let Some((v, page, _)) = held {
                held_dead |= !live.contains(&(v.uid, page));
            }
            last.retain(|k, _| live.contains(k));
            writes.retain(|k, _| live.contains(k));
            calls_seen.retain(|k, _| live.contains(k));
            refused.retain(|k| live.contains(k));
            for (k, n) in &writes {
                let bound = 1 + 2 * calls_seen.get(k).copied().unwrap_or(0);
                assert!(*n <= bound, "seed {seed:#x} step {step}: the request of {k:?} was written {n} times in one life (bound {bound})\n{}", log[log.len().saturating_sub(90)..].join("\n"));
            }
            pager::check(&w).unwrap_or_else(|e| panic!("seed {seed:#x} step {step}: {e}"));
        }
    }
    // (the model reaches what it is about: keys are born often, calls join a claim in flight, and a second write happens)
    assert!(births > 4_000, "{births} keys born");
    assert!(
        steps_with_join_while_sending > 300,
        "{steps_with_join_while_sending} joins during a write"
    );
    assert!(resends > 300, "{resends} second writes");
}

// ---- STR10, B3: a refusal for the server's budget ends the calls that wait on a key, not its faults ----

const BUDGET: u32 = 22; // (an encoded failure result: any value above 1 says "failed")

fn end_calls(w: &mut ArenaWaiters, key: (u64, u64)) -> usize {
    let mut total = 0;
    loop {
        let mut out = [pager::Woken::default(); pager::BATCH];
        let (n, more) = pager::end_calls_pages(w, (key.0, key.1, key.1 + 1), BUDGET, &mut out);
        total += n;
        if !more {
            return total;
        }
    }
}

#[test]
fn a_fault_that_a_call_joined_stays_when_the_call_is_refused_for_the_budget_and_is_asked_again_as_a_fault(
) {
    let mut w = ArenaWaiters::default();
    let f = w.make_fault(1, vmo(1), 8);
    pager::link(&mut w, f);
    assert_eq!(drain(&mut w), vec![((1, 8), true)]);
    // (a call joins: the server sees a second request, with 0, and refuses it for its budget)
    let c = w.make(2, vmo(1), 8);
    pager::link(&mut w, c);
    assert_eq!(drain(&mut w), vec![((1, 8), false)]);
    assert_eq!(end_calls(&mut w, (1, 8)), 1);
    assert_eq!(w.result(c), BUDGET, "the call is ended with the status");
    assert!(w.linked(f), "the fault is still waiting");
    assert_eq!(w.result(f), 0);
    // (its page is asked for again, as a fault's, once)
    assert_eq!(drain(&mut w), vec![((1, 8), true)]);
    assert!(!pager::has_unsent(&w));
    pager::check(&w).unwrap();
}

#[test]
fn a_key_a_call_made_and_a_fault_joined_is_asked_again_as_a_fault_after_the_call_is_refused() {
    let mut w = ArenaWaiters::default();
    let c = w.make(1, vmo(1), 3);
    let f = w.make_fault(2, vmo(1), 3);
    pager::link(&mut w, c);
    pager::link(&mut w, f);
    assert_eq!(drain(&mut w), vec![((1, 3), false)]);
    assert_eq!(end_calls(&mut w, (1, 3)), 1);
    assert!(w.linked(f) && !w.linked(c));
    assert_eq!(drain(&mut w), vec![((1, 3), true)]);
    pager::check(&w).unwrap();
}

#[test]
fn a_fault_whose_request_said_fault_is_not_ended_by_a_refusal_for_the_budget() {
    // (a server that refuses a fault's own request for its budget leaves the fault waiting, like one that never answers: no loop, no kill)
    let mut w = ArenaWaiters::default();
    let f = w.make_fault(1, vmo(1), 8);
    pager::link(&mut w, f);
    assert_eq!(drain(&mut w), vec![((1, 8), true)]);
    assert_eq!(end_calls(&mut w, (1, 8)), 0);
    assert!(w.linked(f) && w.result(f) == 0, "the fault waits on");
    assert!(!pager::has_unsent(&w), "and nothing is asked again");
    pager::check(&w).unwrap();
}

#[test]
fn calls_alone_are_all_ended_and_nothing_is_asked_again() {
    let mut w = ArenaWaiters::default();
    let ids: Vec<usize> = (1..=3).map(|t| w.make(t, vmo(1), 4)).collect();
    for &i in &ids {
        pager::link(&mut w, i);
    }
    drain(&mut w);
    assert_eq!(end_calls(&mut w, (1, 4)), 3);
    assert!(ids.iter().all(|&i| w.result(i) == BUDGET));
    assert!(!pager::has_unsent(&w));
    pager::check(&w).unwrap();
}

#[test]
fn a_request_being_written_when_the_call_is_refused_is_written_again_as_a_fault_when_its_writer_is_done(
) {
    let mut w = ArenaWaiters::default();
    let f = w.make_fault(1, vmo(1), 8);
    let c = w.make(2, vmo(1), 8);
    pager::link(&mut w, f);
    pager::link(&mut w, c);
    // (the request is being written, as a call's)
    let (v, page) = pager::claim(&mut w).unwrap();
    assert!(!pager::sending_fault(&w));
    assert_eq!(end_calls(&mut w, (1, 8)), 1);
    assert!(
        pager::claim_done(&mut w, (v, page), true),
        "the writer looks again"
    );
    assert_eq!(drain(&mut w), vec![((1, 8), true)]);
    pager::check(&w).unwrap();
}

#[test]
fn a_request_still_unsent_when_the_call_is_refused_is_written_once_as_a_fault() {
    let mut w = ArenaWaiters::default();
    let f = w.make_fault(1, vmo(1), 8);
    let c = w.make(2, vmo(1), 8);
    pager::link(&mut w, f);
    pager::link(&mut w, c);
    assert_eq!(end_calls(&mut w, (1, 8)), 1);
    assert_eq!(drain(&mut w), vec![((1, 8), true)]);
}

#[test]
fn more_calls_than_a_batch_are_all_ended_and_the_fault_is_asked_again_once() {
    let mut w = ArenaWaiters::default();
    let f = w.make_fault(1, vmo(1), 8);
    pager::link(&mut w, f);
    drain(&mut w);
    let calls: Vec<usize> = (0..pager::BATCH as u64 * 2 + 1)
        .map(|t| w.make(10 + t, vmo(1), 8))
        .collect();
    for &c in &calls {
        pager::link(&mut w, c);
    }
    drain(&mut w);
    assert_eq!(end_calls(&mut w, (1, 8)), calls.len());
    assert!(calls.iter().all(|&c| w.result(c) == BUDGET));
    assert!(w.linked(f));
    assert_eq!(drain(&mut w), vec![((1, 8), true)]);
    pager::check(&w).unwrap();
}

#[test]
fn exactly_a_batch_of_calls_leaves_the_fault_waiting() {
    let mut w = ArenaWaiters::default();
    let f = w.make_fault(1, vmo(1), 8);
    pager::link(&mut w, f);
    let calls: Vec<usize> = (0..pager::BATCH as u64)
        .map(|t| w.make(10 + t, vmo(1), 8))
        .collect();
    for &c in &calls {
        pager::link(&mut w, c);
    }
    drain(&mut w);
    assert_eq!(end_calls(&mut w, (1, 8)), calls.len());
    assert!(
        w.linked(f) && w.result(f) == 0,
        "the fault is not ended by a second pass"
    );
    assert_eq!(drain(&mut w), vec![((1, 8), true)]);
}

fn end_range(w: &mut ArenaWaiters, uid: u64, first: u64, end: u64) -> usize {
    let mut total = 0;
    loop {
        let mut out = [pager::Woken::default(); pager::BATCH];
        let (n, more) = pager::end_calls_pages(w, (uid, first, end), BUDGET, &mut out);
        total += n;
        if !more {
            return total;
        }
    }
}

#[test]
fn a_second_pass_of_one_refusal_does_not_end_the_fault_the_first_spared() {
    // (B-1: page 8 has a fault and a call, page 9 has a batch of calls: the first pass ends page 8's call, asks its fault again, fills the batch on page 9 and comes again)
    let mut w = ArenaWaiters::default();
    let f = w.make_fault(1, vmo(1), 8);
    pager::link(&mut w, f);
    drain(&mut w);
    let c8 = w.make(2, vmo(1), 8);
    pager::link(&mut w, c8);
    drain(&mut w);
    let c9: Vec<usize> = (0..pager::BATCH as u64)
        .map(|t| w.make(10 + t, vmo(1), 9))
        .collect();
    for &c in &c9 {
        pager::link(&mut w, c);
    }
    drain(&mut w);
    assert_eq!(end_range(&mut w, 1, 8, 10), 1 + c9.len());
    assert!(!w.linked(c8) && c9.iter().all(|&c| !w.linked(c)));
    assert!(
        w.linked(f) && w.result(f) == 0,
        "the fault was spared by every pass"
    );
    assert_eq!(drain(&mut w), vec![((1, 8), true)], "and asked for once");
    pager::check(&w).unwrap();
}

#[test]
fn a_fault_is_not_ended_when_the_call_that_made_the_word_0_request_has_left() {
    // (B-2: a call makes the key, a fault joins, the request goes out with 0, the call is interrupted, the server refuses the request for its budget)
    let mut w = ArenaWaiters::default();
    let c = w.make(1, vmo(1), 8);
    let f = w.make_fault(2, vmo(1), 8);
    pager::link(&mut w, c);
    pager::link(&mut w, f);
    assert_eq!(drain(&mut w), vec![((1, 8), false)]);
    pager::cancel(&mut w, c);
    assert_eq!(end_range(&mut w, 1, 8, 9), 0);
    assert!(w.linked(f) && w.result(f) == 0, "the fault waits on");
    assert_eq!(
        drain(&mut w),
        vec![((1, 8), true)],
        "its page is asked for as a fault's, once"
    );
    // (and a second refusal, of that request, ends nothing and asks nothing)
    assert_eq!(end_range(&mut w, 1, 8, 9), 0);
    assert!(w.linked(f) && !pager::has_unsent(&w));
    pager::check(&w).unwrap();
}

#[test]
fn the_refusal_of_a_gone_request_does_not_touch_the_fault_of_a_key_born_after_it() {
    // (B-2: a call alone, its request written with 0, the call leaves and the entry goes; a fault makes a new entry and its request says fault; the old request is refused)
    let mut w = ArenaWaiters::default();
    let c = w.make(1, vmo(1), 8);
    pager::link(&mut w, c);
    drain(&mut w);
    pager::cancel(&mut w, c);
    let f = w.make_fault(2, vmo(1), 8);
    pager::link(&mut w, f);
    assert_eq!(drain(&mut w), vec![((1, 8), true)]);
    assert_eq!(end_range(&mut w, 1, 8, 9), 0);
    assert!(w.linked(f) && w.result(f) == 0);
    assert!(
        !pager::has_unsent(&w),
        "the server has a request with 1 already"
    );
    // (the same with the new request not yet written)
    let g = w.make_fault(3, vmo(1), 9);
    pager::link(&mut w, g);
    assert_eq!(end_range(&mut w, 1, 9, 10), 0);
    assert!(w.linked(g));
    assert_eq!(drain(&mut w), vec![((1, 9), true)]);
    pager::check(&w).unwrap();
}

#[test]
fn a_call_that_joins_while_the_key_is_being_written_again_keeps_its_bit() {
    // (B-3: the request is being written as a call's, the refusal ends the call and marks the key to be asked again, a new call joins, the writer is done)
    let mut w = ArenaWaiters::default();
    let f = w.make_fault(1, vmo(1), 8);
    let c = w.make(2, vmo(1), 8);
    pager::link(&mut w, f);
    pager::link(&mut w, c);
    let (v, page) = pager::claim(&mut w).unwrap();
    assert!(!pager::sending_fault(&w));
    assert_eq!(end_range(&mut w, 1, 8, 9), 1);
    let c2 = w.make(3, vmo(1), 8);
    pager::link(&mut w, c2);
    assert!(pager::claim_done(&mut w, (v, page), true));
    assert_eq!(
        drain(&mut w),
        vec![((1, 8), false)],
        "a call waits on the key: the request is written with 0, not 1"
    );
    pager::check(&w).unwrap();
}
