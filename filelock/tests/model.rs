//! STR13: the lock table against a byte-array reference. Five owners make random requests, unlocks, cancels and drops over a small file whose last
//! cell stands for "to the end"; after every step the records the table holds, what `test` says and which queued requests were granted are compared with
//! the reference, which keeps the kind each owner holds on each byte and the queue as a list.

use filelock::{Conflict, Kind, Locks, Range, Reply, Sink, END};

const N: u64 = 24; // cells 0..N-1 are bytes; a range that ends at N runs to the end of the file

fn real(e: u64) -> u64 {
    if e >= N {
        END
    } else {
        e
    }
}

fn cell(e: u64) -> u64 {
    if e == END {
        N
    } else {
        e
    }
}

#[derive(Default)]
struct Rec {
    granted: Vec<u64>,
    dropped: Vec<u64>,
    /// Tags that cannot be told (waiters that have gone).
    dead: Vec<u64>,
}

impl Sink for Rec {
    fn granted(&mut self, tag: u64) -> bool {
        if self.dead.contains(&tag) {
            // (a sink that cannot tell a waiter lets go of its tag itself: the table does not call `dropped` for it)
            self.dropped.push(tag);
            return false;
        }
        self.granted.push(tag);
        true
    }
    fn dropped(&mut self, tag: u64) {
        self.dropped.push(tag);
    }
}

#[derive(Clone)]
struct W {
    ticket: u64,
    owner: usize,
    kind: Kind,
    s: u64,
    e: u64,
    tag: u64,
}

const OWNERS: usize = 5;

struct Model {
    // [owner][byte]
    held: [[Option<Kind>; N as usize]; OWNERS],
    queue: Vec<W>,
}

fn clash(a: Kind, b: Kind) -> bool {
    a == Kind::Exclusive || b == Kind::Exclusive
}

impl Model {
    fn new() -> Model {
        Model {
            held: [[None; N as usize]; OWNERS],
            queue: Vec::new(),
        }
    }

    fn conflicts_held(&self, owner: usize, kind: Kind, s: u64, e: u64) -> bool {
        (0..OWNERS)
            .filter(|&o| o != owner)
            .any(|o| (s..e).any(|b| self.held[o][b as usize].is_some_and(|k| clash(k, kind))))
    }

    /// Is a request (the queue's `upto` first entries are the earlier ones) held up by an earlier queued one?
    fn held_back(&self, owner: usize, kind: Kind, s: u64, e: u64, upto: usize) -> bool {
        self.queue[..upto].iter().any(|x| {
            let rival = if x.owner == owner {
                x.kind != kind
            } else {
                clash(x.kind, kind)
            };
            // (a request that the asker's own held ranges hold up is behind the asker already)
            let behind_me = x.owner != owner
                && (x.s..x.e)
                    .any(|b| self.held[owner][b as usize].is_some_and(|k| clash(k, x.kind)));
            rival && !behind_me && x.s < e && s < x.e
        })
    }

    fn set(&mut self, owner: usize, kind: Option<Kind>, s: u64, e: u64) {
        for b in s..e {
            self.held[owner][b as usize] = kind;
        }
    }

    /// The merged records of an owner.
    fn records(&self, owner: usize) -> Vec<(u64, u64, Kind)> {
        let mut out: Vec<(u64, u64, Kind)> = Vec::new();
        for b in 0..N {
            if let Some(k) = self.held[owner][b as usize] {
                match out.last_mut() {
                    Some(l) if l.1 == b && l.2 == k => l.1 = b + 1,
                    _ => out.push((b, b + 1, k)),
                }
            }
        }
        out
    }

    /// Grant what can go, in arrival order, as the table promises; a request whose tag is `dead` cannot be told and is dropped. Returns the tags
    /// granted and dropped.
    fn regrant(&mut self, dead: &[u64]) -> (Vec<u64>, Vec<u64>) {
        let (mut got, mut dropped) = (Vec::new(), Vec::new());
        'again: loop {
            for i in 0..self.queue.len() {
                let w = self.queue[i].clone();
                let earlier = self.held_back(w.owner, w.kind, w.s, w.e, i);
                if !earlier && !self.conflicts_held(w.owner, w.kind, w.s, w.e) {
                    self.queue.remove(i);
                    if dead.contains(&w.tag) {
                        dropped.push(w.tag);
                    } else {
                        self.set(w.owner, Some(w.kind), w.s, w.e);
                        got.push(w.tag);
                    }
                    continue 'again;
                }
            }
            return (got, dropped);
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
    fn below(&mut self, n: u64) -> u64 {
        self.next() % n
    }
}

fn check(locks: &Locks, m: &Model, rng: &mut Rng, step: usize) {
    for o in 0..OWNERS {
        let mut got: Vec<(u64, u64, Kind)> = Vec::new();
        locks.held(o as u64, &mut |r, k| got.push((r.start, cell(r.end), k)));
        assert_eq!(got, m.records(o), "step {step}: records of owner {o}");
    }
    // what `test` says, for a random request
    let o = rng.below(OWNERS as u64) as usize;
    let s = rng.below(N);
    let e = s + 1 + rng.below(N - s);
    let kind = if rng.below(2) == 0 {
        Kind::Shared
    } else {
        Kind::Exclusive
    };
    let want: Vec<(u64, u64, Kind, usize)> = (0..OWNERS)
        .filter(|&x| x != o)
        .flat_map(|x| m.records(x).into_iter().map(move |r| (r.0, r.1, r.2, x)))
        .filter(|r| r.0 < e && s < r.1 && clash(r.2, kind))
        .collect();
    let first = want.iter().map(|r| r.0).min();
    let got: Option<Conflict> = locks.test(
        o as u64,
        kind,
        Range {
            start: s,
            end: real(e),
        },
    );
    assert_eq!(got.map(|c| c.range.start), first, "step {step}: test");
    if let Some(c) = got {
        assert!(
            want.iter().any(|r| r.0 == c.range.start
                && r.1 == cell(c.range.end)
                && r.2 == c.kind
                && r.3 as u64 == c.owner
                && c.pid == 100 + c.owner),
            "step {step}: test names a record the model has"
        );
    }
}

fn sorted(mut v: Vec<u64>) -> Vec<u64> {
    v.sort();
    v
}

fn run(seed: u64, steps: usize, with_dead: bool) {
    let mut rng = Rng(seed);
    let mut locks = Locks::new(64, false);
    let mut m = Model::new();
    let mut rec = Rec::default();
    for o in 0..OWNERS {
        locks
            .open_owner(o as u64, 1, 10 + o as u64, 100 + o as u64)
            .unwrap();
    }
    let mut next_tag = 1u64;
    let mut hist: std::collections::HashMap<u64, W> = std::collections::HashMap::new();
    for step in 0..steps {
        let before = m.held;
        rec.granted.clear();
        rec.dropped.clear();
        let o = rng.below(OWNERS as u64) as usize;
        let s = rng.below(N);
        let e = s + 1 + rng.below(N - s);
        let r = Range {
            start: s,
            end: real(e),
        };
        let (mut want_g, mut want_d): (Vec<u64>, Vec<u64>) = (Vec::new(), Vec::new());
        match rng.below(10) {
            0..=4 => {
                let kind = if rng.below(2) == 0 {
                    Kind::Shared
                } else {
                    Kind::Exclusive
                };
                let wait = rng.below(2) == 0;
                let tag = next_tag;
                next_tag += 1;
                if with_dead && wait && rng.below(4) == 0 {
                    rec.dead.push(tag);
                }
                let reply = locks.request(o as u64, kind, r, wait.then_some(tag), &mut rec);
                let blocked =
                    m.conflicts_held(o, kind, s, e) || m.held_back(o, kind, s, e, m.queue.len());
                match reply {
                    Ok(Reply::Granted) => {
                        assert!(!blocked, "step {step}: granted over a conflict");
                        m.set(o, Some(kind), s, e);
                        (want_g, want_d) = m.regrant(&rec.dead);
                    }
                    Ok(Reply::Busy) => assert!(blocked && !wait, "step {step}: busy"),
                    Ok(Reply::Queued(t)) => {
                        assert!(blocked && wait, "step {step}: queued");
                        let w = W {
                            ticket: t,
                            owner: o,
                            kind,
                            s,
                            e,
                            tag,
                        };
                        hist.insert(tag, w.clone());
                        m.queue.push(w);
                    }
                    Ok(Reply::Deadlock) => panic!("step {step}: deadlock with detection off"),
                    Err(e) => panic!("step {step}: {e:?}"),
                }
            }
            5..=7 => {
                locks.unlock(o as u64, r, &mut rec).unwrap();
                m.set(o, None, s, e);
                (want_g, want_d) = m.regrant(&rec.dead);
            }
            8 => {
                // cancel a queued request (of the owner that made it, or of another, which must fail)
                if !m.queue.is_empty() {
                    let w = m.queue[rng.below(m.queue.len() as u64) as usize].clone();
                    let other = (w.owner + 1) % OWNERS;
                    assert!(!locks.cancel(other as u64, w.ticket, &mut rec));
                    assert!(locks.cancel(w.owner as u64, w.ticket, &mut rec));
                    assert!(!locks.cancel(w.owner as u64, w.ticket, &mut rec));
                    m.queue.retain(|x| x.ticket != w.ticket);
                    (want_g, want_d) = m.regrant(&rec.dead);
                    want_d.push(w.tag);
                }
            }
            _ => {
                locks.drop_owner(o as u64, &mut rec);
                m.set(o, None, 0, N);
                let gone: Vec<u64> = m
                    .queue
                    .iter()
                    .filter(|w| w.owner == o)
                    .map(|w| w.tag)
                    .collect();
                m.queue.retain(|w| w.owner != o);
                (want_g, want_d) = m.regrant(&rec.dead);
                want_d.extend(gone);
                locks
                    .open_owner(o as u64, 1, 10 + o as u64, 100 + o as u64)
                    .unwrap();
            }
        }
        assert_eq!(
            sorted(rec.granted.clone()),
            sorted(want_g),
            "step {step}: granted"
        );
        // (requests that hold each other up are granted in the order they were made; others may go in either order: a downgrade lets a later one through
        // before an earlier one that waited for another range)
        for (i, a) in rec.granted.iter().enumerate() {
            for b in &rec.granted[i + 1..] {
                if a > b {
                    let (x, y) = (&hist[a], &hist[b]);
                    let rival = if x.owner == y.owner {
                        x.kind != y.kind
                    } else {
                        clash(x.kind, y.kind)
                    };
                    // (unless the one granted first held something the other waits for: that one is behind it already)
                    // (or may have: an owner that held anything before, or was granted twice in this step, is not held to the order: what it came to hold was what
                    // the other waited for, and the exemption depends on the order of its grants)
                    let behind = before[x.owner].iter().any(|k| k.is_some())
                        || rec
                            .granted
                            .iter()
                            .filter(|t| hist[t].owner == x.owner)
                            .count()
                            > 1;
                    assert!(
                        !(rival && !behind && x.s < y.e && y.s < x.e),
                        "step {step}: {a} was granted before {b}, which it holds up"
                    );
                }
            }
        }
        assert_eq!(
            sorted(rec.dropped.clone()),
            sorted(want_d),
            "step {step}: dropped"
        );
        assert_eq!(locks.waiting(), m.queue.len(), "step {step}: queued count");
        check(&locks, &m, &mut rng, step);
    }
}

#[test]
fn random_requests_by_five_owners_match_the_byte_array() {
    for seed in 1..=40u64 {
        run(seed.wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1, 3000, false);
    }
}

#[test]
fn requests_whose_waiter_has_gone_are_dropped_and_what_they_held_back_goes_on() {
    for seed in 1..=40u64 {
        run(seed.wrapping_mul(0xd6e8_feb8_6659_fd93) | 1, 3000, true);
    }
}
