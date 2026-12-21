//! The service core against an independent reference: usage is recomputed from the list of live
//! connections and held replies after every step (never kept incrementally), and every refusal must be
//! exactly the one the limits along the chain demand.
use falloc::FVec;
use svc::{AccountId, Accounts, ConnTable, Limits, Refuse, ACCOUNT_BYTES, ROOT};

#[global_allocator]
static A: failalloc::Failing = failalloc::Failing;

struct Rng(u64);
impl Rng {
    fn next(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x >> 12;
        x ^= x << 25;
        x ^= x >> 27;
        self.0 = x;
        x.wrapping_mul(0x2545_f491_4f6c_dd1d)
    }
    fn below(&mut self, n: u64) -> u64 {
        self.next() % n
    }
}

static REFUSED: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

/// The real heap, made to say no at random (FA4): `Injector::run` arms the failing allocator around one operation with the k-th allocation of it
/// refused (for a random small k), one run in `one_in` (0: never). An operation that never reaches its k-th allocation succeeds, and one that does
/// answers `NoMemory` and must have changed nothing, which the recomputation of the books after the step checks.
struct Injector {
    rng: Rng,
    one_in: u64,
    /// The last run had an allocation refused (and answered anyway: it need not have been reached).
    armed_fail: bool,
}

impl Injector {
    fn run<R>(&mut self, op: impl FnOnce() -> R) -> R {
        self.armed_fail = self.one_in != 0 && self.rng.below(self.one_in) == 0;
        failalloc::start(if self.armed_fail {
            1 + self.rng.below(4) as usize
        } else {
            0
        });
        failalloc::arm();
        let r = op();
        failalloc::disarm();
        failalloc::start(0);
        r
    }
}

fn fvec(n: usize) -> FVec<u8> {
    let mut v = FVec::try_with_capacity(n).unwrap();
    v.try_resize(n, 7).unwrap();
    v
}

/// The reference, written from the rules and sharing no code with `svc`: accounts as (parent, normalised limits, alive, depth), and
/// every charge as an item (account it is charged to, which resource, how much). An account's usage is what is charged to it directly
/// plus, if it limits anything (the root, or any finite field), what is charged to every account below it.
#[derive(Default)]
struct Model {
    accts: Vec<(Option<u32>, Limits, bool, u32)>,
    /// (key, account, held bytes)
    conns: Vec<(u64, u32, Option<usize>)>,
}

impl Model {
    fn limiting(&self, a: u32) -> bool {
        a == 0 || self.accts[a as usize].1 != NONE
    }
    fn ancestors(&self, a: u32) -> Vec<u32> {
        let mut out = vec![];
        let mut cur = a;
        while let Some(p) = self.accts[cur as usize].0 {
            out.push(p);
            cur = p;
        }
        out
    }
    /// The accounts a charge to `a` counts in.
    fn charged(&self, a: u32) -> Vec<u32> {
        let mut v = vec![a];
        v.extend(self.ancestors(a).into_iter().filter(|&x| self.limiting(x)));
        v
    }
    fn live_accts(&self) -> Vec<u32> {
        (0..self.accts.len() as u32)
            .filter(|&i| self.accts[i as usize].2)
            .collect()
    }
    /// (conns, held) usage of `a`: connections, held replies, and the records of the accounts opened under accounts it counts for.
    fn usage(&self, a: u32) -> (u32, u32) {
        let (mut conns, mut held) = (0, 0);
        for &(_, acct, h) in &self.conns {
            if self.charged(acct).contains(&a) {
                conns += 1;
                held += h.unwrap_or(0) as u32;
            }
        }
        for x in self.live_accts() {
            if let Some(p) = self.accts[x as usize].0 {
                if self.charged(p).contains(&a) {
                    held += ACCOUNT_BYTES;
                }
            }
        }
        (conns, held)
    }
    fn can(&self, a: u32, conns: u32, held: u32) -> bool {
        self.charged(a).into_iter().all(|c| {
            let (uc, uh) = self.usage(c);
            let l = self.accts[c as usize].1;
            u64::from(uc + conns) <= lim(l.conns) && u64::from(uh + held) <= lim(l.held_bytes)
        })
    }
    /// The least finite limit of a field along the chain of `a`.
    fn least(&self, a: u32, f: fn(&Limits) -> u32) -> u32 {
        let mut least = f(&self.accts[a as usize].1);
        for p in self.ancestors(a) {
            least = least.min(f(&self.accts[p as usize].1));
        }
        least
    }
}

const NONE: Limits = Limits::NONE;

fn lim(v: u32) -> u64 {
    if v == u32::MAX {
        u64::MAX
    } else {
        u64::from(v)
    }
}

#[test]
fn random_walk_against_the_reference() {
    for seed in 1..300u64 {
        let mut rng = Rng(seed.wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1);
        let pool = Limits {
            conns: 40,
            held_bytes: 4096 + 6 * ACCOUNT_BYTES,
            inflight: 8,
            stream_bytes: u64::MAX,
            file_bytes: u32::MAX,
        };
        // (half of the seeds run on a pool with no limit of its own, where only the heap and the depth bound anything)
        let pool = if seed % 2 == 0 { NONE } else { pool };
        let one_in = [0, 7, 3][(seed % 3) as usize];
        let mut acc = Accounts::new(pool).unwrap();
        let mut table: ConnTable<u32> = ConnTable::new();
        let mut m = Model::default();
        // (an independent reference for the hold index: when each held connection was first held)
        let mut since: std::collections::BTreeMap<u64, u64> = std::collections::BTreeMap::new();
        m.accts.push((None, pool, true, 1));
        for step in 0..300 {
            let live = m.live_accts();
            let mut inj = Injector {
                rng: Rng(rng.next() | 1),
                one_in,
                armed_fail: false,
            };
            match rng.below(9) {
                0 => {
                    // open a child account (sometimes deliberately above the parent's room, sometimes equal to it)
                    let parent = live[rng.below(live.len() as u64) as usize];
                    let (pc, ph, pi) = (
                        m.least(parent, |l| l.conns),
                        m.least(parent, |l| l.held_bytes),
                        m.least(parent, |l| l.inflight),
                    );
                    let pick = |rng: &mut Rng, room: u32| match rng.below(4) {
                        0 => u32::MAX,
                        1 => room,
                        2 => room.saturating_add(1).min(u32::MAX - 1),
                        _ => rng.below(u64::from(room.min(100_000)) + 1) as u32,
                    };
                    let lim_ = Limits {
                        conns: pick(&mut rng, pc),
                        held_bytes: pick(&mut rng, ph),
                        inflight: pick(&mut rng, pi),
                        stream_bytes: u64::MAX,
                        file_bytes: u32::MAX,
                    };
                    let r = inj.run(|| acc.open(AccountId(parent), lim_));
                    let depth = m.accts[parent as usize].3;
                    let over = |l: u32, r: u32| l != u32::MAX && l > r;
                    if depth >= 16 {
                        assert_eq!(r, Err(Refuse::Quota), "seed {seed} step {step}: depth");
                    } else if over(lim_.conns, pc)
                        || over(lim_.held_bytes, ph)
                        || over(lim_.inflight, pi)
                    {
                        assert_eq!(r, Err(Refuse::Invalid), "seed {seed} step {step}: looser");
                    } else if !m.can(parent, 0, ACCOUNT_BYTES) {
                        assert_eq!(r, Err(Refuse::Quota), "seed {seed} step {step}: record");
                    } else if r == Err(Refuse::NoMemory) {
                        assert!(
                            inj.armed_fail,
                            "seed {seed} step {step}: no failure was made"
                        );
                        REFUSED.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    } else {
                        let id = r.unwrap_or_else(|e| panic!("seed {seed} step {step}: {e:?}"));
                        // (what equals the least limit above it is stored as none of its own)
                        let norm = |l: u32, r: u32| if l == r { u32::MAX } else { l };
                        let stored = Limits {
                            conns: norm(lim_.conns, pc),
                            held_bytes: norm(lim_.held_bytes, ph),
                            inflight: norm(lim_.inflight, pi),
                            ..lim_
                        };
                        assert_eq!(acc.limits(id), Ok(stored), "seed {seed} step {step}");
                        let rec = (Some(parent), stored, true, depth + 1);
                        if id.0 as usize == m.accts.len() {
                            m.accts.push(rec);
                        } else {
                            assert!(!m.accts[id.0 as usize].2);
                            m.accts[id.0 as usize] = rec;
                        }
                    }
                }
                1..=3 => {
                    let a = live[rng.below(live.len() as u64) as usize];
                    let want = m.can(a, 1, 0);
                    let r = inj.run(|| table.insert(&mut acc, AccountId(a), a));
                    if !want {
                        assert_eq!(r, Err(Refuse::Quota), "seed {seed} step {step}: conn");
                    } else if r == Err(Refuse::NoMemory) {
                        assert!(
                            inj.armed_fail,
                            "seed {seed} step {step}: no failure was made"
                        );
                        REFUSED.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    } else {
                        m.conns.push((r.expect("admitted"), a, None));
                    }
                }
                4 if !m.conns.is_empty() => {
                    let i = rng.below(m.conns.len() as u64) as usize;
                    let (k, ..) = m.conns.swap_remove(i);
                    assert!(table.remove(&mut acc, k).is_some());
                    since.remove(&k);
                }
                5 if !m.conns.is_empty() => {
                    let i = rng.below(m.conns.len() as u64) as usize;
                    let (k, a, held) = m.conns[i];
                    let n = 1 + rng.below(1500) as usize;
                    let bytes = fvec(n);
                    let r = inj.run(|| table.hold(&mut acc, k, bytes, None, step));
                    if held.is_some() {
                        assert_eq!(r, Err(Refuse::Invalid));
                    } else if !m.can(a, 0, n as u32) {
                        assert_eq!(r, Err(Refuse::Quota), "seed {seed} step {step}: held");
                    } else if r == Err(Refuse::NoMemory) {
                        assert!(
                            inj.armed_fail,
                            "seed {seed} step {step}: no failure was made"
                        );
                        REFUSED.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    } else {
                        assert!(r.is_ok());
                        m.conns[i].2 = Some(n);
                        since.insert(k, step);
                    }
                }
                6 if !m.conns.is_empty() => {
                    let i = rng.below(m.conns.len() as u64) as usize;
                    let (k, ..) = m.conns[i];
                    let was = m.conns[i].2;
                    let h = table.take_held(&mut acc, k);
                    assert_eq!(h.as_ref().map(|h| h.bytes.len()), was);
                    m.conns[i].2 = None;
                    let first = since.remove(&k);
                    // sometimes put it back (the queue was still full): it must fit again, it just left
                    if let Some(h) = h {
                        if rng.below(2) == 0 {
                            table
                                .rehold(&mut acc, k, h)
                                .expect("what was just released fits again");
                            m.conns[i].2 = was;
                            since.insert(k, first.unwrap());
                        }
                    }
                }
                7 => {
                    // expiry: exactly the holds older than the timeout
                    let now = step + 50;
                    // (the keys whose hold is older than the timeout: ended one at a time, oldest first, as the server does, and held again after)
                    let mut got = vec![];
                    let mut probe = Vec::new();
                    while let Some(k) = table.first_expired(now, 30) {
                        got.push(k);
                        let h = table.take_held(&mut acc, k).expect("held");
                        probe.push((k, h));
                    }
                    for (k, h) in probe {
                        table.rehold(&mut acc, k, h).expect("fits again");
                    }
                    got.sort_unstable();
                    let want: Vec<u64> = since
                        .iter()
                        .filter(|(_, &s)| now - s >= 30)
                        .map(|(&k, _)| k)
                        .collect();
                    assert_eq!(got, want, "seed {seed} step {step}: the expired holds");
                    assert_eq!(
                        table.next_expiry(30),
                        since.values().min().map(|s| s + 30),
                        "seed {seed} step {step}: the first expiry"
                    );
                    assert_eq!(
                        table.held_keys().count(),
                        since.len(),
                        "seed {seed} step {step}: the holds"
                    );
                    assert!(got.iter().all(|k| table.is_held(*k)));
                    let held_keys: Vec<u64> = table.held_keys().collect();
                    assert!(got.iter().all(|k| held_keys.contains(k)));
                    // the loop's deadline for ending connections: the first instant at which something has expired
                    match table.next_expiry(30) {
                        None => assert!(held_keys.is_empty(), "seed {seed} step {step}"),
                        Some(t) => {
                            assert!(
                                table.first_expired(t, 30).is_some(),
                                "seed {seed} step {step}"
                            );
                            assert!(
                                table.first_expired(t - 1, 30).is_none(),
                                "seed {seed} step {step}"
                            );
                        }
                    }
                }
                8 if live.len() > 1 => {
                    let a = live[1 + rng.below(live.len() as u64 - 1) as usize];
                    let busy = m.conns.iter().any(|c| c.1 == a)
                        || m.accts
                            .iter()
                            .enumerate()
                            .any(|(i, x)| x.2 && x.0 == Some(a) && i as u32 != a);
                    let r = acc.close(AccountId(a));
                    assert_eq!(
                        r.is_ok(),
                        !busy,
                        "seed {seed} step {step}: closing account {a}"
                    );
                    if r.is_ok() {
                        m.accts[a as usize].2 = false;
                    }
                }
                _ => {}
            }
            // the incremental books equal the recomputation, and no limit is exceeded anywhere
            assert_eq!(acc.count(), m.live_accts().len(), "seed {seed} step {step}");
            for a in 0..m.accts.len() as u32 {
                if !m.accts[a as usize].2 {
                    assert_eq!(acc.usage(AccountId(a)), Err(Refuse::NoSuchAccount));
                    continue;
                }
                let (c, h) = m.usage(a);
                let (uc, uh, _) = acc.usage(AccountId(a)).unwrap();
                assert_eq!(
                    (uc, uh),
                    (c, h),
                    "seed {seed} step {step}: usage of account {a}"
                );
                let l = m.accts[a as usize].1;
                assert!(
                    u64::from(c) <= lim(l.conns) && u64::from(h) <= lim(l.held_bytes),
                    "seed {seed} step {step}: account {a} over its limits"
                );
            }
            assert_eq!(table.len(), m.conns.len());
        }
        // everything released: nothing is charged anywhere
        let all: Vec<u64> = table.keys().collect();
        for k in all {
            table.remove(&mut acc, k);
        }
        // ... and the accounts, deepest first: their records come back too
        let mut rest = m.live_accts();
        rest.retain(|&a| a != 0);
        rest.sort_by_key(|&a| std::cmp::Reverse(m.accts[a as usize].3));
        for a in rest {
            assert_eq!(acc.close(AccountId(a)), Ok(()), "seed {seed}");
        }
        assert_eq!(acc.count(), 1);
        assert_eq!(
            acc.usage(ROOT).unwrap(),
            (0, 0, 0),
            "seed {seed}: books not back to zero"
        );
    }
}

#[test]
fn the_walk_was_refused_memory_at_random() {
    // (runs after the walk in no order: the walk is its own test, so run a short one here to see the injection bites)
    let before = REFUSED.load(std::sync::atomic::Ordering::Relaxed);
    random_walk_against_the_reference();
    assert!(REFUSED.load(std::sync::atomic::Ordering::Relaxed) > before);
}

#[test]
fn inflight_and_violations_and_keys() {
    let mut acc = Accounts::new(Limits {
        conns: 4,
        held_bytes: 1000,
        inflight: 2,
        stream_bytes: u64::MAX,
        file_bytes: u32::MAX,
    })
    .unwrap();
    let child = acc
        .open(
            ROOT,
            Limits {
                conns: 2,
                held_bytes: 500,
                inflight: 1,
                stream_bytes: u64::MAX,
                file_bytes: u32::MAX,
            },
        )
        .unwrap();
    assert_eq!(acc.charge_inflight(child), Ok(()));
    assert_eq!(
        acc.charge_inflight(child),
        Err(Refuse::Quota),
        "the child's own limit"
    );
    assert_eq!(acc.charge_inflight(ROOT), Ok(()));
    assert_eq!(
        acc.charge_inflight(ROOT),
        Err(Refuse::Quota),
        "the pool: the child's one counts there too"
    );
    acc.release_inflight(child);
    acc.release_inflight(ROOT);
    assert_eq!(acc.usage(ROOT).unwrap().2, 0);
    acc.note_violation(child);
    acc.note_violation(child);
    assert_eq!(acc.violations(child), Ok(2));
    assert_eq!(
        acc.violations(ROOT),
        Ok(0),
        "counted against the account, not the pool"
    );
    // keys are never reused while the server runs
    let mut t: ConnTable<()> = ConnTable::new();
    let a = t.insert(&mut acc, ROOT, ()).unwrap();
    t.remove(&mut acc, a);
    let b = t.insert(&mut acc, ROOT, ()).unwrap();
    assert_ne!(a, b);
    // a looser child is refused; an unknown account is reported
    assert_eq!(
        acc.open(
            child,
            Limits {
                conns: 3,
                held_bytes: 1,
                inflight: 1,
                stream_bytes: u64::MAX,
                file_bytes: u32::MAX,
            }
        ),
        Err(Refuse::Invalid)
    );
    assert_eq!(
        acc.open(
            AccountId(99),
            Limits {
                conns: 1,
                held_bytes: 1,
                inflight: 1,
                stream_bytes: u64::MAX,
                file_bytes: u32::MAX,
            }
        ),
        Err(Refuse::NoSuchAccount)
    );
    assert_eq!(
        acc.close(ROOT),
        Err(Refuse::Invalid),
        "the pool is never closed"
    );
}
