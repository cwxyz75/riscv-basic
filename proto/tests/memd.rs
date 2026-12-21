//! T322 (OD252): `memd`'s protocol and its decisions as pure logic, the acceptance check of the host half.
//!
//! * the **victim** is the largest *marked* job by committed pages, ties by the lowest koid, and **never an unmarked one**, whatever the list holds
//!   (property-tested against a reference, with a mutation: a chooser that ignores the mark fails the property);
//! * the **reactor** (what memd does when the level or the clock changes): nothing at NORMAL; at LOW and CRITICAL a trim, repeated while the level
//!   holds; a kill only at CRITICAL, with a victim, after the trim at CRITICAL had its grace, **one at a time** (the next waits for the level to leave
//!   CRITICAL or for the settle time to pass);
//! * the **trim target** never exceeds what is resident, shrinks with the level and is nothing at NORMAL;
//! * the wire: every request and reply round-trips, a malformed one is refused and none panics.

use proto::memd::*;

/// A small deterministic generator (the host tests of this repository use the same idea: a seed, reproducible).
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

fn random_jobs(r: &mut Rng) -> Vec<Job> {
    let n = r.below(9) as usize;
    (0..n)
        .map(|_| Job {
            // (few koids and few sizes, so that ties are common)
            koid: 1 + r.below(6),
            pages: r.below(5) * 100,
            marked: r.below(2) == 0,
        })
        .collect()
}

/// The reference: the largest marked job with any pages, the lowest koid among equals, the first of identical ones.
fn reference(jobs: &[Job]) -> Option<usize> {
    let mut best: Option<usize> = None;
    for (i, j) in jobs.iter().enumerate() {
        if !j.marked || j.pages == 0 {
            continue;
        }
        best = match best {
            None => Some(i),
            Some(b) => {
                let k = &jobs[b];
                if j.pages > k.pages || (j.pages == k.pages && j.koid < k.koid) {
                    Some(i)
                } else {
                    Some(b)
                }
            }
        };
    }
    best
}

#[test]
fn the_victim_is_the_largest_marked_job_and_never_an_unmarked_one() {
    let mut r = Rng(0x9e37_79b9_7f4a_7c15);
    for _ in 0..20_000 {
        let jobs = random_jobs(&mut r);
        let got = choose_victim(&jobs);
        assert_eq!(got, reference(&jobs), "{jobs:?}");
        if let Some(i) = got {
            let v = jobs[i];
            assert!(v.marked, "an unmarked job was chosen: {jobs:?}");
            assert!(v.pages > 0);
            for j in jobs.iter().filter(|j| j.marked) {
                assert!(
                    j.pages < v.pages || (j.pages == v.pages && j.koid >= v.koid),
                    "{j:?} beats the victim {v:?} in {jobs:?}"
                );
            }
        }
    }
}

#[test]
fn no_marked_job_with_pages_is_no_victim() {
    assert_eq!(choose_victim(&[]), None);
    // the biggest job of all is not marked
    let jobs = [
        Job {
            koid: 1,
            pages: 1_000_000,
            marked: false,
        },
        Job {
            koid: 2,
            pages: 10,
            marked: true,
        },
    ];
    assert_eq!(choose_victim(&jobs), Some(1));
    let none = [
        Job {
            koid: 1,
            pages: 1_000_000,
            marked: false,
        },
        Job {
            koid: 2,
            pages: 0,
            marked: true,
        },
    ];
    assert_eq!(
        choose_victim(&none),
        None,
        "a marked job with nothing to give is no victim"
    );
    // ties go to the lowest koid, whatever the order
    let tie = |a: u64, b: u64| {
        [
            Job {
                koid: a,
                pages: 50,
                marked: true,
            },
            Job {
                koid: b,
                pages: 50,
                marked: true,
            },
        ]
    };
    assert_eq!(choose_victim(&tie(7, 3)), Some(1));
    assert_eq!(choose_victim(&tie(3, 7)), Some(0));
}

#[test]
fn the_trim_target_never_exceeds_what_is_resident() {
    for resident in [0u64, 1, 2, 3, 7, 100, 4096, 1 << 20] {
        assert_eq!(
            trim_target(resident, Level::Normal),
            resident,
            "NORMAL trims nothing"
        );
        let low = trim_target(resident, Level::Low);
        let crit = trim_target(resident, Level::Critical);
        assert!(low <= resident && crit <= low, "{resident}: {low} {crit}");
        assert_eq!(low, resident / 2, "LOW keeps half");
        assert_eq!(crit, 0, "CRITICAL gives every clean page back");
    }
}

/// The reactor against a clock: the steps a test drives.
fn run(re: &mut Reactor, level: Level, victim: bool, from: u64, to: u64) -> Vec<(u64, Act)> {
    let mut acts = Vec::new();
    let mut t = from;
    while t <= to {
        // (a step may answer more than one action over the same instant: ask until it has none)
        let mut n = 0;
        while let Some(a) = re.step(t, level, victim) {
            n += 1;
            assert!(n <= 8, "the reactor answers without end at {t}: {acts:?}"); // a runaway fails, it does not eat the machine
            if a == Act::Kill {
                re.killed(t);
            }
            acts.push((t, a));
        }
        t += 10;
    }
    acts
}

#[test]
fn nothing_happens_at_normal() {
    let mut re = Reactor::new();
    assert!(run(&mut re, Level::Normal, true, 0, 10_000).is_empty());
}

#[test]
fn low_trims_and_repeats_while_it_holds_and_kills_nothing() {
    let mut re = Reactor::new();
    let acts = run(&mut re, Level::Low, true, 0, 3_500);
    assert!(
        acts.iter().all(|(_, a)| *a == Act::Trim(Level::Low)),
        "{acts:?}"
    );
    let times: Vec<u64> = acts.iter().map(|a| a.0).collect();
    assert_eq!(
        times,
        vec![0, TRIM_PERIOD, 2 * TRIM_PERIOD, 3 * TRIM_PERIOD]
    );
}

#[test]
fn critical_trims_first_then_kills_once_and_waits() {
    let mut re = Reactor::new();
    let acts = run(&mut re, Level::Critical, true, 0, SETTLE - 10);
    assert_eq!(acts[0], (0, Act::Trim(Level::Critical)));
    let kills: Vec<&(u64, Act)> = acts.iter().filter(|a| a.1 == Act::Kill).collect();
    assert_eq!(kills.len(), 1, "one at a time: {acts:?}");
    assert!(
        kills[0].0 >= TRIM_GRACE,
        "the trim had its grace first: {acts:?}"
    );
    // a second only after the settle time from the first kill, while the level stays CRITICAL
    let first = kills[0].0;
    let more = run(&mut re, Level::Critical, true, SETTLE, first + SETTLE + 100);
    let again: Vec<u64> = more
        .iter()
        .filter(|a| a.1 == Act::Kill)
        .map(|a| a.0)
        .collect();
    assert_eq!(again.len(), 1, "{more:?}");
    assert!(again[0] >= first + SETTLE, "{more:?}");
}

#[test]
fn a_second_kill_waits_for_the_level_to_leave_critical_or_the_settle_time() {
    let mut re = Reactor::new();
    let a = run(&mut re, Level::Critical, true, 0, 2 * TRIM_GRACE);
    let first = a.iter().find(|a| a.1 == Act::Kill).expect("a kill").0;
    // the level falls to LOW at once and comes back: the gate is open again, with no wait for the settle time
    let b = run(&mut re, Level::Low, true, first + 10, first + 20);
    assert!(b.iter().all(|a| a.1 != Act::Kill));
    let c = run(
        &mut re,
        Level::Critical,
        true,
        first + 30,
        first + 30 + 2 * TRIM_GRACE,
    );
    assert!(
        c.iter().any(|a| a.1 == Act::Kill),
        "CRITICAL again after the level left it: {c:?}"
    );
}

#[test]
fn no_victim_no_kill_and_a_later_victim_is_killed() {
    let mut re = Reactor::new();
    let a = run(&mut re, Level::Critical, false, 0, 3 * TRIM_PERIOD);
    assert!(a.iter().all(|a| a.1 != Act::Kill), "{a:?}");
    let b = run(
        &mut re,
        Level::Critical,
        true,
        3 * TRIM_PERIOD + 10,
        3 * TRIM_PERIOD + 20,
    );
    assert!(b.iter().any(|a| a.1 == Act::Kill), "{b:?}");
}

#[test]
fn the_reactor_never_kills_outside_critical_or_twice_in_a_settle_time() {
    let mut r = Rng(42);
    for _ in 0..300 {
        let mut re = Reactor::new();
        let mut t = 0u64;
        let mut level = Level::Normal;
        let mut last_kill: Option<u64> = None;
        let mut left_critical_since_kill = true;
        for _ in 0..400 {
            t += 1 + r.below(120);
            if r.below(7) == 0 {
                level = [Level::Normal, Level::Low, Level::Critical][r.below(3) as usize];
            }
            if level != Level::Critical {
                left_critical_since_kill = true;
            }
            let victim = r.below(4) != 0;
            while let Some(a) = re.step(t, level, victim) {
                match a {
                    Act::Kill => {
                        assert_eq!(level, Level::Critical, "a kill outside CRITICAL");
                        assert!(victim, "a kill with no victim");
                        if let Some(k) = last_kill {
                            assert!(
                                left_critical_since_kill || t >= k + SETTLE,
                                "two kills in one settle time at {t} (the last at {k})"
                            );
                        }
                        re.killed(t);
                        last_kill = Some(t);
                        left_critical_since_kill = false;
                    }
                    Act::Trim(l) => assert_eq!(l, level, "a trim for the level it is at"),
                }
            }
            if let Some(w) = re.next_wake(t, victim) {
                assert!(w >= t, "the next wake is not in the past");
            }
        }
    }
}

#[test]
fn requests_and_replies_round_trip() {
    for (op, payload) in [
        (OP_MARK, &b""[..]),
        (OP_POLICY, &[HONOR_OFFERS][..]),
        (OP_SCOPE, &[1u8][..]),
        (OP_PAGER, &7u64.to_le_bytes()[..]),
        (OP_REPORT, &9u64.to_le_bytes()[..]),
        (OP_STAT, &b""[..]),
    ] {
        let m = encode_request(5, op, payload).unwrap().to_vec();
        let r = decode_request(&m).expect("decodes");
        assert_eq!((r.txid, r.op, r.payload), (5, op, payload));
    }
    assert_eq!(decode_request(&[1, 2, 3]).err(), Some(None));
    // a header too short for an operation still tells which request it was
    assert_eq!(decode_request(&[5, 0, 0, 0, 1]).err(), Some(Some(5)));
}

#[test]
fn the_stat_record_and_the_notices_round_trip() {
    let s = Stat {
        level: Level::Low,
        committed: 123,
        limit: 456,
        cache_pages: 789,
        swap_total: 0,
        swap_free: 0,
        trims: 3,
        released: 44,
        kills: 2,
        last_victim: 99,
        marks: 5,
        pagers: 6,
    };
    let b = s.encode().unwrap().to_vec();
    assert_eq!(Stat::decode(&b), Some(s));
    assert_eq!(Stat::decode(&b[..b.len() - 1]), None);
    let reply = encode_reply(7, status::OK, &b).unwrap().to_vec();
    let r = decode_reply(&reply).expect("a reply");
    assert_eq!((r.txid, r.status), (7, status::OK));
    assert_eq!(Stat::decode(r.payload), Some(s));
    for l in [Level::Low, Level::Critical] {
        let n = encode_notice(l).unwrap().to_vec();
        let r = decode_reply(&n).expect("a notice");
        assert_eq!(r.txid, 0, "a notice has no request");
        assert_eq!(notice_level(&r), Some(l));
    }
    // a reply that is a reply is no notice
    assert_eq!(notice_level(&decode_reply(&reply).unwrap()), None);
}

#[test]
fn no_malformed_message_panics_the_decoders() {
    let mut r = Rng(7);
    let good = encode_request(1, OP_STAT, &[]).unwrap().to_vec();
    let reply = encode_reply(1, 0, &[1, 2, 3]).unwrap().to_vec();
    for _ in 0..5_000 {
        for base in [&good, &reply] {
            let mut m = base.clone();
            for _ in 0..1 + r.below(3) {
                if m.is_empty() {
                    break;
                }
                let i = r.below(m.len() as u64) as usize;
                m[i] = r.next() as u8;
            }
            m.truncate(r.below(m.len() as u64 + 1) as usize);
            let _ = decode_request(&m);
            let _ = decode_reply(&m);
            let _ = Stat::decode(&m);
        }
    }
}

#[test]
fn a_critical_level_with_nothing_to_end_does_not_wake_the_service_in_a_loop() {
    // the default image marks nothing: the service waits for the next trim or a change of level, never for a deadline that has passed
    let mut re = Reactor::new();
    let mut t = 0;
    let mut wakes = 0u64;
    while t <= 5_000 {
        let mut n = 0;
        while let Some(a) = re.step(t, Level::Critical, false) {
            n += 1;
            assert!(n <= 8, "the reactor answers without end at {t}");
            assert!(matches!(a, Act::Trim(_)), "{a:?}");
        }
        let w = re.next_wake(t, false).expect("a trim is still due");
        assert!(
            w > t,
            "the next wake at {t} is {w}: a service asked for it would spin"
        );
        wakes += 1;
        t = w;
    }
    assert!(wakes <= 8, "{wakes} wakes in 5 s: one a trim period");
    // with a victim, after a kill and the level still CRITICAL, the settle time is waited for, and once it has passed it is not asked for again
    let mut re = Reactor::new();
    let acts = run(&mut re, Level::Critical, true, 0, 400);
    assert!(acts.iter().any(|a| a.1 == Act::Kill));
    let w = re.next_wake(400, true).expect("a deadline");
    assert!(w > 400, "{w}");
    let late = 400 + SETTLE + 50;
    let _ = run(&mut re, Level::Critical, true, 410, late);
    let w = re.next_wake(late, true).expect("the next trim");
    assert!(w > late, "no deadline in the past: {w}");
}

// ---- the book (QDEF3): the tables without counts, indexed, with kept figures ----------------------------------------------------------

use std::collections::BTreeMap;

/// A plain-list reference of what `OP_STAT` shows for a scope (and for the machine): every figure summed from the lists.
#[derive(Default)]
struct Ref {
    /// scope id -> (marks koids)
    scopes: BTreeMap<u32, ()>,
    marks: Vec<(u64, Option<u32>)>,
    /// key -> (scope, pages)
    pagers: Vec<(u64, u32, u64)>,
}

impl Ref {
    fn figures(&self, scope: Option<u32>) -> (u64, u64, u64) {
        let mine = |s: u32| scope.is_none_or(|t| t == s);
        let cache = self.pagers.iter().filter(|p| mine(p.1)).map(|p| p.2).sum();
        let pagers = self.pagers.iter().filter(|p| mine(p.1)).count() as u64;
        let marks = self
            .marks
            .iter()
            .filter(|m| scope.is_none() || m.1 == scope)
            .count() as u64;
        (cache, pagers, marks)
    }
}

fn got(b: &Book, scope: Option<u32>) -> (u64, u64, u64) {
    let f = b.figures(scope);
    (f.cache_pages, f.pagers, f.marks)
}

#[test]
fn stat_reads_kept_figures() {
    // the figures equal a plain sum after a seeded random run of registrations, reports, closes, marks, kills and scope drops
    for seed in 1..60u64 {
        let mut r = Rng(seed.wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1);
        let mut b = Book::new();
        let mut rf = Ref::default();
        let mut next_key = 100u64;
        let mut next_koid = 1000u64;
        for step in 0..400 {
            let ids: Vec<u32> = rf.scopes.keys().copied().collect();
            match r.below(9) {
                0 => {
                    let id = b.open_scope(7, 0).unwrap();
                    rf.scopes.insert(id, ());
                }
                1 if !ids.is_empty() => {
                    let s = ids[r.below(ids.len() as u64) as usize];
                    let koid = next_koid;
                    next_koid += 1;
                    assert!(b.add_mark(koid, 9, Some(s)).unwrap());
                    rf.marks.push((koid, Some(s)));
                }
                2 => {
                    let koid = next_koid;
                    next_koid += 1;
                    assert!(b.add_mark(koid, 9, None).unwrap());
                    assert!(!b.add_mark(koid, 9, None).unwrap(), "a job is marked once");
                    rf.marks.push((koid, None));
                }
                3 if !ids.is_empty() => {
                    let s = ids[r.below(ids.len() as u64) as usize];
                    let key = next_key;
                    next_key += 1;
                    let pages = r.below(1000);
                    b.pager_set(s, key, None, pages).unwrap();
                    rf.pagers.push((key, s, pages));
                }
                4 if !rf.pagers.is_empty() => {
                    // a report: the pages change
                    let i = r.below(rf.pagers.len() as u64) as usize;
                    let (key, s, old) = rf.pagers[i];
                    let pages = r.below(1000);
                    b.pager_set(s, key, Some(old), pages).unwrap();
                    rf.pagers[i].2 = pages;
                }
                5 if !rf.pagers.is_empty() => {
                    let i = r.below(rf.pagers.len() as u64) as usize;
                    let (key, s, pages) = rf.pagers.remove(i);
                    b.pager_gone(s, key, pages);
                }
                6 if !rf.marks.is_empty() => {
                    let i = r.below(rf.marks.len() as u64) as usize;
                    let (koid, _) = rf.marks.remove(i);
                    assert_eq!(b.take_mark(koid, r.below(2) == 0), Some(9));
                }
                7 if !ids.is_empty() => {
                    // a scope goes once its pagers (clients) are gone: the book drops it and takes its own marks
                    let s = ids[r.below(ids.len() as u64) as usize];
                    for (key, _, pages) in rf
                        .pagers
                        .iter()
                        .filter(|p| p.1 == s)
                        .copied()
                        .collect::<Vec<_>>()
                    {
                        b.pager_gone(s, key, pages);
                    }
                    rf.pagers.retain(|p| p.1 != s);
                    b.listener_closed(s);
                    let mut closed = Vec::new();
                    assert_eq!(b.drop_scope_if_done(s, |h| closed.push(h)), Some(7));
                    let own = rf.marks.iter().filter(|m| m.1 == Some(s)).count();
                    assert_eq!(closed.len(), own, "exactly the scope's own marks go");
                    rf.marks.retain(|m| m.1 != Some(s));
                    rf.scopes.remove(&s);
                }
                _ => {}
            }
            assert_eq!(
                got(&b, None),
                rf.figures(None),
                "seed {seed} step {step}: machine"
            );
            for &s in rf.scopes.keys() {
                assert_eq!(
                    got(&b, Some(s)),
                    rf.figures(Some(s)),
                    "seed {seed} step {step}: scope {s}"
                );
            }
            assert_eq!(b.marks(), rf.marks.len());
            assert_eq!(b.pagers(), rf.pagers.len());
        }
    }
}

#[test]
fn stat_costs_the_same_with_one_and_with_a_thousand_marks_and_pagers() {
    let mut cost = Vec::new();
    for n in [1u64, 1000] {
        let mut b = Book::new();
        let scopes: Vec<u32> = (0..100).map(|_| b.open_scope(7, 0).unwrap()).collect();
        for i in 0..n {
            let s = scopes[(i % 100) as usize];
            b.add_mark(1000 + i, 9, Some(s)).unwrap();
            b.pager_set(s, 10_000 + i, None, 5).unwrap();
        }
        let before = b.steps();
        for &s in &scopes {
            let _ = b.figures(Some(s));
        }
        let _ = b.figures(None);
        cost.push(b.steps() - before);
    }
    assert_eq!(cost[0], cost[1], "a figure is read, never summed");
    assert_eq!(
        cost[0], 101,
        "one lookup for each of the 100 scopes and the machine's"
    );
}

#[test]
fn a_pass_that_finds_no_victim_closes_the_gate_for_a_settle_time() {
    let mut re = Reactor::new();
    // past the grace at CRITICAL: the reactor says kill, the pass finds nobody
    let mut now = 0;
    let mut kills = 0;
    while now <= TRIM_GRACE + 10 {
        while let Some(a) = re.step(now, Level::Critical, true) {
            if a == Act::Kill {
                kills += 1;
                re.no_victim(now);
            }
        }
        now += 10;
    }
    assert_eq!(kills, 1, "one pass, not one for every step");
    // and again once the settle time has passed
    let from = now;
    while now <= from + SETTLE + 20 {
        while let Some(a) = re.step(now, Level::Critical, true) {
            if a == Act::Kill {
                kills += 1;
                re.no_victim(now);
            }
        }
        now += 10;
    }
    assert_eq!(kills, 2, "the next pass comes after the settle time");
}

#[test]
fn normal_reads_no_job() {
    let mut b = Book::new();
    for level in [Level::Normal, Level::Low, Level::Critical] {
        assert!(
            !b.needs_jobs(level),
            "no marks: nothing to read at {level:?}"
        );
    }
    b.add_mark(5, 9, None).unwrap();
    assert!(
        !b.needs_jobs(Level::Normal),
        "memd's loop makes no job_usage call at NORMAL"
    );
    assert!(!b.needs_jobs(Level::Low), "nor at LOW");
    assert!(
        b.needs_jobs(Level::Critical),
        "at CRITICAL with marks it does"
    );
}

#[test]
fn dropping_a_scope_visits_its_own_marks() {
    let mut b = Book::new();
    let big = b.open_scope(7, 0).unwrap();
    let small = b.open_scope(8, 0).unwrap();
    for i in 0..998 {
        b.add_mark(i, 9, Some(big)).unwrap();
    }
    b.add_mark(5000, 10, Some(small)).unwrap();
    b.add_mark(5001, 11, Some(small)).unwrap();
    b.listener_closed(small);
    let before = b.steps();
    let mut closed = Vec::new();
    assert_eq!(b.drop_scope_if_done(small, |h| closed.push(h)), Some(8));
    assert_eq!(b.steps() - before, 2, "its two marks among a thousand");
    closed.sort();
    assert_eq!(closed, [10, 11]);
    assert_eq!(b.marks(), 998);
    // a scope with a listener or a client is not dropped
    assert_eq!(b.drop_scope_if_done(big, |_| {}), None);
    b.client_added(big);
    b.listener_closed(big);
    assert_eq!(b.drop_scope_if_done(big, |_| {}), None);
    b.client_removed(big);
    assert_eq!(b.drop_scope_if_done(big, |_| {}), Some(7));
    assert_eq!(b.marks(), 0);
}

#[test]
fn the_pager_walk_is_a_cursor_over_the_set() {
    let mut b = Book::new();
    let s = b.open_scope(7, 0).unwrap();
    for k in [30u64, 10, 20] {
        b.pager_set(s, k, None, 1).unwrap();
    }
    let mut seen = Vec::new();
    let mut at = None;
    while let Some(k) = b.pager_after(at) {
        seen.push(k);
        at = Some(k);
    }
    assert_eq!(seen, [10, 20, 30]);
    assert_eq!(b.steps(), 3);
}
