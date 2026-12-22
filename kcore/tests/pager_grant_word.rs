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

#[test]
fn the_last_word_of_every_key_a_call_waits_on_is_0_over_100000_random_steps() {
    for seed in [0x9E37_79B9_7F4A_7C15u64, 0xD1B5_4A32_D192_ED03] {
        let mut s = seed;
        let mut next = move |n: u64| {
            s ^= s << 13;
            s ^= s >> 7;
            s ^= s << 17;
            s % n
        };
        let mut w = ArenaWaiters::default();
        let mut linked: Vec<(usize, bool, (u64, u64))> = vec![];
        let mut last: HashMap<(u64, u64), bool> = HashMap::new();
        let mut tid = 0u64;
        for step in 0..50_000 {
            match next(100) {
                0..=44 => {
                    let key = (1 + next(3), next(8));
                    let fault = next(2) == 0;
                    tid += 1;
                    let id = if fault {
                        w.make_fault(tid, vmo(key.0), key.1)
                    } else {
                        w.make(tid, vmo(key.0), key.1)
                    };
                    pager::link(&mut w, id);
                    linked.push((id, fault, key));
                }
                45..=59 if !linked.is_empty() => {
                    let i = next(linked.len() as u64) as usize;
                    let (id, _, _) = linked.swap_remove(i);
                    pager::cancel(&mut w, id);
                }
                60..=79 => {
                    if let Some((v, page)) = pager::claim(&mut w) {
                        let fault = pager::sending_fault(&w);
                        let written = next(4) != 0;
                        pager::claim_done(&mut w, (v, page), written);
                        if written {
                            last.insert((v.uid, page), fault);
                        }
                    }
                }
                _ => {
                    // (a quiescent point: everything unsent is written; then the check)
                    while let Some((k, fault)) = write_next(&mut w, true) {
                        last.insert(k, fault);
                    }
                    for &(id, fault, key) in &linked {
                        if !w.linked(id) {
                            continue;
                        }
                        if !fault {
                            assert_eq!(
                                last.get(&key),
                                Some(&false),
                                "seed {seed:#x} step {step}: a call waits on {key:?} and the server's last word is not 0"
                            );
                        }
                    }
                    pager::check(&w).unwrap();
                }
            }
        }
    }
}
