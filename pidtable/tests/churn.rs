//! SGN7: groups, sessions, stand-ins and signals under random operations. After each: a group's members are those that say they are in it,
//! a caller reaches only what it sees, what cannot be caught acts on the process named, and nothing is kept that nobody will act on.

use pidtable::{flags, Act, Pid, State, Table, Target, INIT};
use std::collections::{BTreeMap, BTreeSet};

struct Rng(u64);
impl Rng {
    fn next(&mut self, n: u64) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0 % n
    }
}

/// Write everything owed and take it: what the holder of each connection does.
fn drain(t: &mut Table<()>) {
    while let Some((p, m)) = t.next_message() {
        t.written(p, m, &mut |_, _| {});
        if let pidtable::Message::Signal(s) = m {
            t.ack(p, 1 << (s - 1));
        }
    }
}

fn check(t: &mut Table<()>, live: &BTreeSet<Pid>) {
    let mut groups: BTreeMap<Pid, BTreeSet<Pid>> = BTreeMap::new();
    for &p in live {
        let Some(i) = t.info(p) else { continue };
        groups.entry(i.pgid).or_default().insert(p);
    }
    for (&g, want) in &groups {
        let mut got = BTreeSet::new();
        t.group_members(g, &mut |p| {
            got.insert(p);
        });
        let mut walked = BTreeSet::new();
        let mut at = 0;
        while let Some(next) = t.walk(Target::Group(g), at, 3, &mut |p| {
            walked.insert(p);
        }) {
            at = next;
        }
        t.walk(Target::Group(g), at, usize::MAX, &mut |p| {
            walked.insert(p);
        });
        assert_eq!((&got, &walked), (want, want), "group {g}");
    }
}

#[test]
fn groups_sessions_stand_ins_and_signals_under_churn() {
    for seed in 1..=60u64 {
        let mut rng = Rng(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1);
        let mut t = Table::new(()).unwrap();
        let mut live = BTreeSet::from([INIT]);
        for step in 0..600 {
            let pick = |rng: &mut Rng, live: &BTreeSet<Pid>| {
                *live
                    .iter()
                    .nth(rng.next(live.len() as u64) as usize)
                    .unwrap()
            };
            let (a, b) = (pick(&mut rng, &live), pick(&mut rng, &live));
            let sig = [2, 9, 15, 17, 18, 19, 20][rng.next(7) as usize];
            match rng.next(12) {
                0 | 1 if live.len() < 40 => {
                    let fl = [0, flags::FORK, flags::NEW_SESSION, flags::NEW_SCOPE]
                        [rng.next(4) as usize];
                    if let Ok(p) = t.reserve(a, fl, ()) {
                        if rng.next(4) != 0 {
                            t.bind(p).unwrap();
                        }
                        live.insert(p);
                    }
                }
                2 => {
                    let seen = t.sees(a, b);
                    let group = if rng.next(2) == 0 {
                        0
                    } else {
                        pick(&mut rng, &live)
                    };
                    let ok = t.setpgid(a, b, group).is_ok();
                    assert!(
                        !ok || seen,
                        "seed {seed} step {step}: an unseen process moved"
                    );
                }
                3 => {
                    let _ = t.setsid(a);
                }
                4 => {
                    let named = t.info(b).map(|i| i.state);
                    let seen = t.sees(a, b);
                    let dest = t.destination(b);
                    let sent = t.signal(a, b, sig);
                    assert!(
                        sent.is_err() || seen,
                        "seed {seed} step {step}: an unseen signal"
                    );
                    // (what `pidd` does with the process named, when the signal went on to another)
                    if sent.is_ok()
                        && dest != b
                        && sig == 9
                        && named == Some(State::Running)
                        && b != INIT
                    {
                        assert_eq!(
                            t.raise(b, sig),
                            Act::Kill(-1),
                            "seed {seed} step {step}: immune"
                        );
                    }
                }
                5 => {
                    let _ = t.forward(a, b);
                }
                6 => t.stopped(a, rng.next(2) == 0),
                7 => {
                    let mask = |rng: &mut Rng| rng.next(1 << 20);
                    let (c, i, k) = (mask(&mut rng), mask(&mut rng), mask(&mut rng));
                    if a != INIT && t.set_sets(a, c, i, k).is_ok() {
                        while t.held(a).is_some() {}
                        let kept = t.info(a).unwrap();
                        if kept.state == State::Running && !t.is_stopped(a) {
                            let nobody = kept.pending & !(kept.caught | kept.blocked);
                            drain(&mut t);
                            let after = t.info(a).unwrap().pending;
                            assert_eq!(
                                after & nobody,
                                0,
                                "seed {seed} step {step}: kept for nobody"
                            );
                        }
                    }
                }
                8 => {
                    if t.info(a).is_some_and(|i| i.state == State::Reserved) {
                        t.bind(a).unwrap();
                        while t.held(a).is_some() {}
                    }
                }
                9 if a != INIT => t.exit(a, 0, &mut |_, _| {}),
                10 => {
                    if let Some(parent) = t.info(a).map(|i| i.ppid) {
                        t.reap(parent, a, &mut |_, _| {});
                    }
                }
                _ => drain(&mut t),
            }
            while t.step(64, &mut |_, _| {}) {}
            live.retain(|&p| t.info(p).is_some());
            check(&mut t, &live);
        }
    }
}
