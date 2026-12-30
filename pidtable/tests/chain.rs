//! D39: a chain's members are counted, and its maker hears once, when and only when the last has gone. Random reservations, binds,
//! `fork`s, ends, `exec`s, cancellations, new sessions and reparentings against a reference that counts by looking at everyone, with
//! connections that refuse (held and fetched), and allocations that fail.

use pidtable::{flags, Error, Message, Pid, Table, INIT};
use std::collections::{BTreeMap, BTreeSet};

#[global_allocator]
static A: failalloc::Failing = failalloc::Failing;

struct Rng(u64);
impl Rng {
    fn next(&mut self, n: u64) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0 % n
    }
    fn pick(&mut self, v: &[Pid]) -> Option<Pid> {
        (!v.is_empty()).then(|| v[self.next(v.len() as u64) as usize])
    }
}

/// A live process (reserved or running): the chain it is of (who made it, and its number).
#[derive(Clone, Copy)]
struct Live {
    chain: Option<(Pid, u64)>,
    running: bool,
}

#[derive(Default)]
struct Model {
    live: BTreeMap<Pid, Live>,
    /// The chains that have a member.
    open: BTreeSet<(Pid, u64)>,
    /// The chains that have none, whose maker has not heard: each exactly once.
    owed: BTreeSet<(Pid, u64)>,
}

impl Model {
    fn gone(&mut self, pid: Pid) {
        let Some(e) = self.live.remove(&pid) else {
            return;
        };
        // (what a maker that has gone was to hear is nobody's)
        self.owed.retain(|&(m, _)| m != pid);
        if let Some(c) = e.chain {
            if !self.live.values().any(|l| l.chain == Some(c)) {
                self.open.remove(&c);
                if self.live.contains_key(&c.0) {
                    assert!(self.owed.insert(c));
                }
            }
        }
    }

    fn hear(&mut self, pid: Pid, m: Message) {
        if let Message::ChainEnded { tag } = m {
            assert!(
                self.owed.remove(&(pid, tag)),
                "chain {tag} of {pid}: told twice, early or to the wrong one"
            );
        }
    }
}

/// Write some or all of what is owed, or refuse it and have it fetched.
fn pump(
    t: &mut Table<()>,
    m: &mut Model,
    rng: &mut Rng,
    fetched: &mut BTreeMap<Pid, u32>,
    all: bool,
) {
    let mut n = 0;
    while let Some((p, msg)) = t.next_message() {
        if !all && (n > 4 || rng.next(3) == 0) {
            break;
        }
        n += 1;
        assert!(n < 100_000, "{p} is written the same thing without end");
        if msg == Message::Ask {
            t.written(p, msg, &mut |_, _| {});
        } else if rng.next(5) == 0 {
            t.hold(p);
        } else {
            t.written(p, msg, &mut |_, _| {});
            m.hear(p, msg);
            if let Message::Signal(s) = msg {
                t.ack(p, 1 << (s - 1));
            }
        }
    }
    let pids: Vec<Pid> = m.live.keys().copied().collect();
    for p in pids {
        if !all && rng.next(3) != 0 {
            continue;
        }
        // (bounded: news that is never done with fails the test, not the machine)
        for turn in 0.. {
            assert!(turn < 10_000, "{p} is told of the same thing without end");
            let have = fetched.get(&p).copied().unwrap_or(0);
            let (got, now) = t.fetch(p, have, &mut |_, _| {});
            fetched.insert(p, now);
            match got {
                Some(msg) => m.hear(p, msg),
                None => break,
            }
            if !all {
                break;
            }
        }
    }
}

fn settle(t: &mut Table<()>, m: &mut Model, rng: &mut Rng, fetched: &mut BTreeMap<Pid, u32>) {
    while t.busy() {
        t.step(1 + rng.next(3) as usize, &mut |_, _| {});
    }
    while t.owed() || !m.owed.is_empty() {
        let before = m.owed.len();
        pump(t, m, rng, fetched, true);
        assert!(
            t.owed() || m.owed.len() < before || m.owed.is_empty(),
            "lost: {:?}",
            m.owed
        );
    }
}

#[test]
fn the_news_comes_once_when_the_last_member_has_gone() {
    let mut ended = 0u64;
    for seed in 1..=200u64 {
        let mut rng = Rng(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1);
        let mut t = Table::new(()).unwrap();
        let mut m = Model::default();
        let mut fetched = BTreeMap::new();
        let mut tag = 0;
        // reservations given up: they reserve nothing more, told of or not
        let mut given_up: Vec<Pid> = Vec::new();
        // two makers, each of no chain
        for _ in 0..2 {
            let p = t.reserve(INIT, flags::NEW_SESSION, ()).unwrap();
            t.bind(p).unwrap();
            t.no_events(p);
            m.live.insert(
                p,
                Live {
                    chain: None,
                    running: true,
                },
            );
        }
        for _ in 0..800 {
            let running: Vec<Pid> = m
                .live
                .iter()
                .filter(|(_, l)| l.running)
                .map(|(&p, _)| p)
                .collect();
            let reserved: Vec<Pid> = m
                .live
                .iter()
                .filter(|(_, l)| !l.running)
                .map(|(&p, _)| p)
                .collect();
            let armed = rng.next(8) == 0;
            match rng.next(10) {
                0..=2 => {
                    if rng.next(8) == 0 {
                        let Some(p) = rng.pick(&given_up) else {
                            continue;
                        };
                        if !m.live.contains_key(&p) && t.info(p).is_some() {
                            assert_eq!(t.reserve(p, 0, ()), Err(Error::NoProcess), "{p}");
                        }
                        continue;
                    }
                    // (a reservation's connection is served as a running process's is)
                    let all: Vec<Pid> = m.live.keys().copied().collect();
                    let Some(parent) = rng.pick(&all) else { break };
                    let root = rng.next(2) == 0;
                    let mut fl = [
                        0,
                        flags::FORK,
                        flags::AUTOREAP,
                        flags::NEW_SESSION,
                        flags::NEW_SCOPE,
                    ][rng.next(5) as usize];
                    let Live {
                        chain: mine,
                        running: runs,
                    } = m.live[&parent];
                    let may_start = mine.is_none() && runs;
                    if root {
                        fl |= flags::CHAIN;
                        tag += 1;
                    }
                    if armed {
                        failalloc::start(1 + rng.next(6) as usize);
                        failalloc::arm();
                    }
                    let r = t.reserve_chain(parent, fl, tag, ());
                    failalloc::disarm();
                    match r {
                        Ok(p) => {
                            // (a member of a chain cannot leave it for one of its own)
                            assert!(!root || may_start, "{parent} left its chain");
                            let chain = if root { Some((parent, tag)) } else { mine };
                            if let Some(c) = chain {
                                m.open.insert(c);
                            }
                            m.live.insert(
                                p,
                                Live {
                                    chain,
                                    running: false,
                                },
                            );
                        }
                        Err(Error::Permission) => assert!(root && !may_start),
                        Err(Error::NoMemory) => assert!(armed),
                        Err(Error::TooDeep) => {}
                        Err(e) => panic!("{e:?}"),
                    }
                }
                3 => {
                    let Some(p) = rng.pick(&reserved) else {
                        continue;
                    };
                    t.bind(p).unwrap();
                    m.live.get_mut(&p).unwrap().running = true;
                }
                4 => {
                    // (the two makers end now and then, but rarely)
                    let Some(p) = rng.pick(&running) else {
                        continue;
                    };
                    if m.live[&p].chain.is_none() && rng.next(20) != 0 {
                        continue;
                    }
                    t.exit(p, 0, &mut |_, _| {});
                    m.gone(p);
                }
                5 => {
                    let Some(p) = rng.pick(&reserved) else {
                        continue;
                    };
                    if rng.next(2) == 0 {
                        // (listed to its parent first, or not: the unused one is told of as gone)
                        let parent = t.info(p).unwrap().ppid;
                        t.children_page(parent, 0, 100, &mut |_| {});
                        t.cancel(p, &mut |_, _| {});
                        m.gone(p);
                        given_up.push(p);
                    } else {
                        let parent = t.info(p).unwrap().ppid;
                        if t.end_reserved(parent, p, 1) {
                            m.gone(p);
                        }
                    }
                }
                6 => {
                    let Some(p) = rng.pick(&running) else {
                        continue;
                    };
                    if t.exec_prepare(p).is_ok() {
                        if rng.next(3) == 0 {
                            t.exec_abort(p);
                        } else {
                            t.exec_commit(p, 0, 0).unwrap();
                            // (as `pidd` does: the new connection has room)
                            t.writable(p);
                        }
                    }
                }
                7 => {
                    let Some(p) = rng.pick(&running) else {
                        continue;
                    };
                    if rng.next(2) == 0 {
                        let _ = t.setsid(p);
                    } else {
                        let _ = t.set_sets(p, 0, if rng.next(2) == 0 { 1 << 16 } else { 0 }, 0);
                    }
                }
                8 => {
                    t.step(1 + rng.next(3) as usize, &mut |_, _| {});
                }
                _ => pump(&mut t, &mut m, &mut rng, &mut fetched, false),
            }
        }
        settle(&mut t, &mut m, &mut rng, &mut fetched);
        ended += tag;
        // every member ends: every chain has been told of, and the table holds none
        let members: Vec<Pid> = m
            .live
            .iter()
            .filter(|(_, l)| l.chain.is_some())
            .map(|(&p, _)| p)
            .collect();
        for p in members {
            if m.live[&p].running {
                t.exit(p, 0, &mut |_, _| {});
            } else {
                t.cancel(p, &mut |_, _| {});
            }
            m.gone(p);
        }
        settle(&mut t, &mut m, &mut rng, &mut fetched);
        assert!(
            m.owed.is_empty() && m.open.is_empty(),
            "seed {seed}: {:?} {:?}",
            m.owed,
            m.open
        );
        assert_eq!(t.chains(), 0, "seed {seed}");
    }
    assert!(ended > 1000);
}

#[test]
fn a_reservation_holds_its_chain_until_it_is_bound_or_given_up() {
    let mut t = Table::new(()).unwrap();
    let shell = t.reserve(INIT, 0, ()).unwrap();
    t.bind(shell).unwrap();
    t.no_events(shell);
    let first = t.reserve_chain(shell, flags::CHAIN, 7, ()).unwrap();
    t.bind(first).unwrap();
    let second = t.reserve(first, 0, ()).unwrap();
    t.exit(first, 0, &mut |_, _| {});
    assert_eq!(t.next_message(), None, "the child in flight counts");
    t.cancel(second, &mut |_, _| {});
    assert_eq!(
        t.next_message(),
        Some((shell, Message::ChainEnded { tag: 7 }))
    );
}

#[test]
fn a_reservation_given_up_counts_no_more_though_its_parent_has_not_heard() {
    let mut t = Table::new(()).unwrap();
    let maker = t.reserve(INIT, 0, ()).unwrap();
    t.bind(maker).unwrap();
    let child = t.reserve_chain(maker, flags::CHAIN, 3, ()).unwrap();
    t.exec_prepare(maker).unwrap();
    t.exec_commit(maker, 0, 0).unwrap();
    t.children_page(maker, 0, 8, &mut |_| {});
    t.cancel(child, &mut |_, _| {});
    assert_eq!(
        t.next_message(),
        Some((maker, Message::ChainEnded { tag: 3 }))
    );
}

#[test]
fn a_reservation_given_up_but_not_yet_told_of_starts_nothing() {
    let mut t = Table::new(()).unwrap();
    let shell = t.reserve(INIT, 0, ()).unwrap();
    t.bind(shell).unwrap();
    t.no_events(shell);
    let member = t.reserve_chain(shell, flags::CHAIN, 1, ()).unwrap();
    t.bind(member).unwrap();
    let child = t.reserve(member, 0, ()).unwrap();
    t.exec_prepare(member).unwrap();
    t.exec_commit(member, 0, 0).unwrap();
    t.children_page(member, 0, 8, &mut |_| {});
    t.cancel(child, &mut |_, _| {});
    // (its connection is still served until its parent has heard: what it reserved would be in no chain)
    assert_eq!(t.reserve(child, 0, ()), Err(Error::NoProcess));
    assert_eq!(
        t.reserve_chain(child, flags::CHAIN, 2, ()),
        Err(Error::NoProcess)
    );
}

#[test]
fn a_maker_that_does_not_read_holds_a_bounded_number_of_chains() {
    let mut t = Table::new(()).unwrap();
    let maker = t.reserve(INIT, 0, ()).unwrap();
    t.bind(maker).unwrap();
    // (a reservation starts none: it asks nothing of its own yet)
    let reserved = t.reserve(maker, 0, ()).unwrap();
    assert_eq!(
        t.reserve_chain(reserved, flags::CHAIN, 0, ()),
        Err(Error::Permission)
    );
    t.cancel(reserved, &mut |_, _| {});
    for tag in 0..u64::from(pidtable::MAX_CHAINS) {
        let p = t.reserve_chain(maker, flags::CHAIN, tag, ()).unwrap();
        t.cancel(p, &mut |_, _| {});
    }
    assert_eq!(t.chains(), pidtable::MAX_CHAINS as usize);
    assert_eq!(
        t.reserve_chain(maker, flags::CHAIN, 9999, ()),
        Err(Error::Full)
    );
    // one heard of makes room for one
    let (p, m) = t.next_message().unwrap();
    t.written(p, m, &mut |_, _| {});
    let p = t.reserve_chain(maker, flags::CHAIN, 9999, ()).unwrap();
    t.cancel(p, &mut |_, _| {});
    // and they all go with their maker
    t.exit(maker, 0, &mut |_, _| {});
    assert_eq!(t.chains(), 0);
}

#[test]
fn a_reservation_given_up_with_one_of_its_own_is_told_of_once() {
    let mut t = Table::new(()).unwrap();
    let parent = t.reserve(INIT, 0, ()).unwrap();
    t.bind(parent).unwrap();
    let child = t.reserve(parent, 0, ()).unwrap();
    t.reserve(child, 0, ()).unwrap();
    t.exec_prepare(parent).unwrap();
    t.exec_commit(parent, 0, 0).unwrap();
    t.children_page(parent, 0, 8, &mut |_| {});
    t.cancel(child, &mut |_, _| {});
    let m = Message::Gone { child };
    assert_eq!(t.next_message(), Some((parent, m)));
    t.written(parent, m, &mut |_, _| {});
    assert_ne!(t.next_message(), Some((parent, m)));
}
