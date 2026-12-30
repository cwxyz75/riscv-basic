//! SGN6: `pidtable` against a plain reference that walks: PIDs unique among the living, the lists exact after random reserves, binds, exits,
//! reaps and reparenting, the scope view against a climb of the parent chain, the work count and the allocation sweep.

use pidtable::{
    flags, Disposition, Error, Message, Pid, ScopeId, State, Table, INIT, MAX_DEPTH, ROOT_SCOPE,
};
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
    fn pick(&mut self, v: &[Pid]) -> Pid {
        v[self.next(v.len() as u64) as usize]
    }
}

#[derive(Clone, Debug)]
struct Ref {
    ppid: Pid,
    pgid: Pid,
    sid: Pid,
    scope: ScopeId,
    state: State,
    autoreap: bool,
    ignores_chld: bool,
}

#[derive(Default)]
struct Model {
    procs: BTreeMap<Pid, Ref>,
    /// The parent scope of each scope (what a climb follows).
    up: BTreeMap<ScopeId, ScopeId>,
    starter: BTreeMap<Pid, Pid>,
}

impl Model {
    /// The slow oracle: climb from the target's scope to the root.
    fn in_view(&self, from: ScopeId, target: Pid) -> bool {
        let Some(t) = self.procs.get(&target) else {
            return false;
        };
        let mut s = t.scope;
        loop {
            if s == from {
                return true;
            }
            match self.up.get(&s) {
                Some(&p) => s = p,
                None => return false,
            }
        }
    }

    fn depth(&self, mut s: ScopeId) -> usize {
        let mut n = 0;
        while let Some(&p) = self.up.get(&s) {
            s = p;
            n += 1;
        }
        n
    }

    fn remove(&mut self, pid: Pid) {
        self.procs.remove(&pid);
        // (a number let go names nobody's starter: the next to have it is another process)
        for s in self.starter.values_mut() {
            if *s == pid {
                *s = INIT;
            }
        }
    }

    fn end(&mut self, pid: Pid, code: Option<i32>) {
        let p = self.procs.get_mut(&pid).unwrap();
        p.state = State::Exited(code.unwrap_or(0));
        let (ppid, sid, auto) = (p.ppid, p.sid, p.autoreap);
        // (a parent that ignores SIGCHLD: the child goes as it ends)
        let ignored = self.procs.get(&ppid).is_some_and(|x| x.ignores_chld);
        let heir = self.starter.get(&sid).copied().unwrap_or(INIT);
        let heir = match self.procs.get(&heir) {
            Some(h) if heir != pid && !matches!(h.state, State::Exited(_)) => heir,
            _ => INIT,
        };
        let kids: Vec<Pid> = self
            .procs
            .iter()
            .filter(|(_, r)| r.ppid == pid)
            .map(|(k, _)| *k)
            .collect();
        for k in kids {
            // (`init` hears of no children: what goes to it is reaped as it ends; any other heir reaps what it is told of, unless it
            // ignores SIGCHLD)
            let heir_ignores = self.procs.get(&heir).is_some_and(|h| h.ignores_chld);
            let c = self.procs.get_mut(&k).unwrap();
            c.ppid = heir;
            c.autoreap |= heir == INIT;
            if matches!(c.state, State::Exited(_)) && (heir == INIT || heir_ignores) {
                self.remove(k);
            }
        }
        if code.is_none() || auto || ignored {
            self.remove(pid);
        }
        // (a session is gone with its last member)
        let live: BTreeSet<Pid> = self.procs.values().map(|r| r.sid).collect();
        self.starter.retain(|s, _| live.contains(s));
    }
}

/// A list of the table's, asked for through a callback.
type Listing<'a> = &'a dyn Fn(&mut dyn FnMut(Pid));

fn check(t: &Table<()>, m: &Model) {
    assert_eq!(t.len(), m.procs.len());
    for (&pid, r) in &m.procs {
        let i = t.info(pid).expect("a living pid");
        assert_eq!(
            (i.ppid, i.pgid, i.sid, i.scope, i.state),
            (r.ppid, r.pgid, r.sid, r.scope, r.state),
            "pid {pid}"
        );
        assert_eq!(i.depth as usize, m.depth(r.scope));
        let list = |f: Listing| {
            let mut v = Vec::new();
            f(&mut |p| v.push(p));
            let n = v.len();
            let s: BTreeSet<Pid> = v.into_iter().collect();
            assert_eq!(s.len(), n, "a list names one twice");
            s
        };
        let want = |f: &dyn Fn(&Ref) -> bool| -> BTreeSet<Pid> {
            m.procs
                .iter()
                .filter(|(_, r)| f(r))
                .map(|(k, _)| *k)
                .collect()
        };
        assert_eq!(list(&|f| t.children(pid, f)), want(&|x| x.ppid == pid));
        assert_eq!(
            list(&|f| t.group_members(r.pgid, f)),
            want(&|x| x.pgid == r.pgid)
        );
        assert_eq!(
            list(&|f| t.scope_members(r.scope, f)),
            want(&|x| x.scope == r.scope)
        );
        assert_eq!(
            list(&|f| t.session_groups(r.sid, f)),
            m.procs
                .values()
                .filter(|x| x.sid == r.sid)
                .map(|x| x.pgid)
                .collect()
        );
        // the view from this entry's scope
        let seen: BTreeSet<Pid> = m
            .procs
            .keys()
            .copied()
            .filter(|&q| m.in_view(r.scope, q))
            .collect();
        for &q in m.procs.keys() {
            assert_eq!(t.in_view(r.scope, q), seen.contains(&q), "{pid} sees {q}");
        }
        let bound: BTreeSet<Pid> = seen
            .iter()
            .copied()
            .filter(|q| m.procs[q].state != State::Reserved)
            .collect();
        let mut listed = BTreeSet::new();
        let mut after = 0;
        while let Some(next) = t.page(r.scope, after, 3, &mut |p| {
            listed.insert(p);
        }) {
            after = next;
        }
        assert_eq!(listed, bound);
        let (running, total, _) = t.summary(r.scope);
        assert_eq!(total as usize, bound.len());
        assert_eq!(
            running as usize,
            bound
                .iter()
                .filter(|q| m.procs[q].state == State::Running)
                .count()
        );
    }
}

/// The list work done, and everything owed to the connections written and acknowledged.
fn drain(t: &mut Table<()>, rng: &mut Rng) {
    while t.busy() {
        t.step(1 + rng.next(3) as usize, &mut |_, _| {});
    }
    while let Some((pid, m)) = t.next_message() {
        t.written(pid, m, &mut |_, _| {});
        if let Message::Signal(s) = m {
            t.ack(pid, 1 << (s - 1));
        }
    }
}

#[test]
fn random_operations_match_the_reference() {
    for seed in 1..40u64 {
        let mut rng = Rng(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1);
        let mut t = Table::new(()).unwrap();
        let mut m = Model::default();
        m.procs.insert(
            INIT,
            Ref {
                ppid: 0,
                pgid: INIT,
                sid: INIT,
                scope: ROOT_SCOPE,
                state: State::Running,
                autoreap: false,
                ignores_chld: false,
            },
        );
        m.starter.insert(INIT, INIT);
        for step in 0..400 {
            let all: Vec<Pid> = m.procs.keys().copied().collect();
            let p = rng.pick(&all);
            match rng.next(8) {
                0..=2 if m.procs.len() < 24 => {
                    let mut fl = 0;
                    if rng.next(3) == 0 {
                        fl |= flags::NEW_SCOPE;
                    }
                    if rng.next(4) == 0 {
                        fl |= flags::NEW_SESSION;
                    }
                    if rng.next(8) == 0 {
                        fl |= flags::AUTOREAP;
                    }
                    let parent = m.procs[&p].clone();
                    match t.reserve(p, fl, ()) {
                        Ok(pid) => {
                            assert!(!matches!(parent.state, State::Exited(_)));
                            assert!(!m.procs.contains_key(&pid), "a living pid given twice");
                            assert!(m.procs.values().all(|r| r.pgid != pid && r.sid != pid));
                            let scope = t.info(pid).unwrap().scope;
                            if fl & flags::NEW_SCOPE != 0 {
                                assert!(!m.up.contains_key(&scope) && scope != parent.scope);
                                m.up.insert(scope, parent.scope);
                            }
                            let new = fl & flags::NEW_SESSION != 0;
                            if new {
                                m.starter.insert(pid, p);
                            }
                            m.procs.insert(
                                pid,
                                Ref {
                                    ppid: p,
                                    pgid: if new { pid } else { parent.pgid },
                                    sid: if new { pid } else { parent.sid },
                                    scope: if fl & flags::NEW_SCOPE != 0 {
                                        scope
                                    } else {
                                        parent.scope
                                    },
                                    state: State::Reserved,
                                    autoreap: fl & flags::AUTOREAP != 0,
                                    ignores_chld: parent.ignores_chld,
                                },
                            );
                        }
                        Err(Error::NoProcess) => {
                            assert!(matches!(parent.state, State::Exited(_)))
                        }
                        Err(e) => panic!("seed {seed} step {step}: {e:?}"),
                    }
                }
                3 => {
                    let ok = m.procs[&p].state == State::Reserved;
                    assert_eq!(t.bind(p).is_ok(), ok);
                    if ok {
                        m.procs.get_mut(&p).unwrap().state = State::Running;
                    }
                }
                4 if p != INIT => {
                    if m.procs[&p].state == State::Running {
                        t.exit(p, 5, &mut |_, _| {});
                        m.end(p, Some(5));
                    } else if m.procs[&p].state == State::Reserved {
                        t.cancel(p, &mut |_, _| {});
                        m.end(p, None);
                    }
                }
                5 => {
                    let par = m.procs[&p].ppid;
                    let ended = matches!(m.procs[&p].state, State::Exited(_)) && par != 0;
                    let running = m.procs[&p].state == State::Running && par != 0;
                    assert_eq!(t.reap(par, p, &mut |_, _| {}), ended || running);
                    if running {
                        m.procs.get_mut(&p).unwrap().autoreap = true;
                    }
                    if ended {
                        m.remove(p);
                        let live: BTreeSet<Pid> = m.procs.values().map(|r| r.sid).collect();
                        m.starter.retain(|s, _| live.contains(s));
                    }
                }
                6 => {
                    let ig = rng.next(3) == 0;
                    let sets = if ig { 1 << 16 } else { 0 };
                    t.set_sets(p, 0, sets, 0).unwrap();
                    m.procs.get_mut(&p).unwrap().ignores_chld = ig;
                }
                _ => {
                    let q = rng.pick(&all);
                    let see = m.in_view(m.procs[&p].scope, q);
                    assert_eq!(t.sees(p, q), see);
                    assert_eq!(t.signal(p, q, 0).is_ok(), see);
                }
            }
            drain(&mut t, &mut rng);
            check(&t, &m);
        }
    }
}

#[test]
fn numbers_rise_and_wrap_past_the_living() {
    let mut t = Table::new(()).unwrap();
    let a = t.reserve(INIT, 0, ()).unwrap();
    assert_eq!(a, 2);
    t.set_next_pid(pidtable::PID_LIMIT - 1);
    let last = t.reserve(INIT, 0, ()).unwrap();
    assert_eq!(last, pidtable::PID_LIMIT - 1);
    let next = t.reserve(INIT, 0, ()).unwrap();
    assert_eq!(next, 3, "1 is init's and 2 is living");
}

#[test]
fn a_new_scope_past_depth_32_is_refused_and_leaves_nothing() {
    let mut t = Table::new(()).unwrap();
    let mut at = INIT;
    for d in 1..=MAX_DEPTH {
        at = t.reserve(at, flags::NEW_SCOPE, ()).unwrap();
        assert_eq!(t.info(at).unwrap().depth as usize, d);
    }
    let n = t.len();
    assert_eq!(t.reserve(at, flags::NEW_SCOPE, ()), Err(Error::TooDeep));
    assert_eq!(t.len(), n);
    t.reserve(at, 0, ()).unwrap();
}

fn told(t: &mut Table<()>, caller: Pid, target: Pid, sig: u32) -> Result<Disposition, Error> {
    t.signal(caller, target, sig).map(|x| x.0)
}

#[test]
fn signals_follow_the_sets() {
    let mut t = Table::new(()).unwrap();
    let a = t.reserve(INIT, 0, ()).unwrap();
    t.bind(a).unwrap();
    let term = 1u64 << 14;
    assert_eq!(told(&mut t, INIT, a, 15), Ok(Disposition::Default));
    t.set_sets(a, term, 1 << 1, 1 << 9).unwrap();
    let child = t.reserve(a, flags::FORK, ()).unwrap();
    let started = t.reserve(a, 0, ()).unwrap();
    // (not bound yet: all but an ignored signal is kept, whatever the default)
    assert_eq!(told(&mut t, a, started, 15), Ok(Disposition::Kept));
    assert_eq!(told(&mut t, a, started, 9), Ok(Disposition::Kept));
    assert_eq!(told(&mut t, a, started, 2), Ok(Disposition::Ignored));
    assert_eq!(t.info(started).unwrap().pending, term | 1 << 8);
    t.bind(started).unwrap();
    // (kept before the bind)
    assert_eq!(told(&mut t, a, child, 15), Ok(Disposition::Kept));
    assert_eq!(t.info(child).unwrap().pending, term);
    assert_eq!(told(&mut t, a, started, 15), Ok(Disposition::Default));
    assert_eq!(told(&mut t, a, started, 2), Ok(Disposition::Ignored));
    assert_eq!(told(&mut t, a, started, 10), Ok(Disposition::Kept));
    t.bind(child).unwrap();
    assert_eq!(told(&mut t, a, child, 9), Ok(Disposition::Default));
}

/// The same table, grown to `n` processes: what a registration and a lookup touch.
fn cost(n: usize, depth: usize) -> (u64, u64) {
    let mut t = Table::new(()).unwrap();
    let mut at = INIT;
    for _ in 0..depth {
        at = t.reserve(at, flags::NEW_SCOPE, ()).unwrap();
    }
    for _ in 0..n {
        let p = t.reserve(at, 0, ()).unwrap();
        t.bind(p).unwrap();
    }
    let w = t.work();
    let p = t.reserve(at, 0, ()).unwrap();
    t.bind(p).unwrap();
    let register = t.work() - w;
    let w = t.work();
    assert!(t.sees(at, p));
    (register, t.work() - w)
}

#[test]
fn work_does_not_grow_with_processes_or_depth() {
    assert_eq!(cost(10, 1), cost(100_000, 1));
    assert_eq!(cost(10, 1).1, cost(10, MAX_DEPTH).1);
    assert_eq!(cost(10, 1).1, cost(100_000, MAX_DEPTH).1);
}

#[test]
fn a_refused_allocation_leaves_the_table_as_it_was() {
    for n in 1..200 {
        let mut t = Table::new(()).unwrap();
        let s = t
            .reserve(INIT, flags::NEW_SCOPE | flags::NEW_SESSION, ())
            .unwrap();
        let before = (t.len(), t.info(INIT), t.info(s), t.summary(ROOT_SCOPE));
        failalloc::start(n);
        failalloc::arm();
        let r = t.reserve(s, flags::NEW_SCOPE | flags::NEW_SESSION, ());
        let made = failalloc::disarm();
        match r {
            Ok(p) => {
                assert!(made < n, "an allocation was refused and the call said yes");
                assert!(t.sees(s, p));
                return;
            }
            Err(e) => {
                assert_eq!(e, Error::NoMemory);
                assert_eq!(
                    before,
                    (t.len(), t.info(INIT), t.info(s), t.summary(ROOT_SCOPE))
                );
            }
        }
    }
    panic!("never succeeded");
}

#[test]
fn a_reused_number_is_not_the_old_starter() {
    let mut t = Table::new(()).unwrap();
    let mut released = |_, ()| {};
    let starter = t.reserve(INIT, 0, ()).unwrap();
    t.bind(starter).unwrap();
    let leader = t.reserve(starter, flags::NEW_SESSION, ()).unwrap();
    t.bind(leader).unwrap();
    let child = t.reserve(leader, 0, ()).unwrap();
    t.bind(child).unwrap();
    t.exit(starter, 0, &mut released);
    while t.step(16, &mut released) {}
    t.reap(INIT, starter, &mut released);
    t.set_next_pid(starter);
    let other = t.reserve(INIT, 0, ()).unwrap();
    assert_eq!(other, starter);
    t.bind(other).unwrap();
    t.exit(leader, 0, &mut released);
    while t.step(16, &mut released) {}
    assert_eq!(t.info(child).unwrap().ppid, INIT);
}
