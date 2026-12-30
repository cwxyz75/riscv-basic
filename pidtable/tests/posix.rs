//! SGN7: groups, sessions, signals and child events, against POSIX's text written as tables.

use pidtable::{flags, Act, Error, Message, Pid, Table, Target, INIT, SIGNALED_BASE};

const INT: u32 = 2;
const KILL: u32 = 9;
const TERM: u32 = 15;
const CHLD: u32 = 17;
const CONT: u32 = 18;
const STOP: u32 = 19;
const TSTP: u32 = 20;
const WINCH: u32 = 28;

fn bit(s: u32) -> u64 {
    1 << (s - 1)
}

/// A running child of `parent`, made as `fork` makes one unless `fl` says otherwise.
fn run(t: &mut Table<()>, parent: Pid, fl: u16) -> Pid {
    let p = t.reserve(parent, fl, ()).unwrap();
    t.bind(p).unwrap();
    p
}

/// Every message owed, written (the signals not acknowledged).
fn messages(t: &mut Table<()>) -> Vec<(Pid, Message)> {
    let mut v = Vec::new();
    while let Some((p, m)) = t.next_message() {
        t.written(p, m, &mut |_, _| {});
        v.push((p, m));
    }
    v
}

fn settle(t: &mut Table<()>) {
    while t.step(64, &mut |_, _| {}) {}
}

/// A session of its own with a shell in it: (`starter`, the leader, a forked child of the leader).
fn session(t: &mut Table<()>) -> (Pid, Pid, Pid) {
    let starter = run(t, INIT, 0);
    let leader = run(t, starter, flags::NEW_SESSION);
    let child = run(t, leader, flags::FORK);
    (starter, leader, child)
}

/// POSIX.1 `setpgid`: every ERRORS row, and what succeeds.
#[test]
fn setpgid_as_posix_says() {
    let mut t = Table::new(()).unwrap();
    let (_, leader, a) = session(&mut t);
    let b = run(&mut t, leader, flags::FORK);
    let image = run(&mut t, leader, 0);
    let grandchild = run(&mut t, a, flags::FORK);
    let other = session(&mut t).2;
    let other_session = run(&mut t, leader, flags::NEW_SESSION | flags::FORK);
    let pgid = |t: &Table<()>, p| t.info(p).unwrap().pgid;

    // (caller, pid, pgid, result)
    let table: &[(Pid, Pid, Pid, Result<(), Error>)] = &[
        // ESRCH: not the caller or a child of it
        (leader, grandchild, 0, Err(Error::NoProcess)),
        (leader, other, 0, Err(Error::NoProcess)),
        (a, b, 0, Err(Error::NoProcess)),
        (leader, 4000, 0, Err(Error::NoProcess)),
        // EACCES: a child that runs its own image
        (leader, image, 0, Err(Error::Access)),
        // EPERM: a session leader; a child in another session; a group of another session or none
        (leader, leader, 0, Err(Error::Permission)),
        (leader, other_session, 0, Err(Error::Permission)),
        (leader, a, other, Err(Error::Permission)),
        (leader, a, 3999, Err(Error::Permission)),
        (leader, a, b, Err(Error::Permission)),
        // success: a child makes its own group, a second joins it, a process moves itself
        (leader, a, 0, Ok(())),
        (leader, b, a, Ok(())),
        (grandchild, 0, a, Ok(())),
        (b, b, 0, Ok(())),
        (b, 0, a, Ok(())),
        (a, 0, leader, Ok(())),
        (a, 0, a, Ok(())),
        // and a child that runs its own image moves itself
        (image, 0, 0, Ok(())),
    ];
    for (n, &(caller, pid, group, want)) in table.iter().enumerate() {
        assert_eq!(t.setpgid(caller, pid, group), want, "row {n}");
    }
    assert_eq!(
        (
            pgid(&t, a),
            pgid(&t, b),
            pgid(&t, grandchild),
            pgid(&t, image)
        ),
        (a, a, a, image)
    );
    // (a group outlives its leader's move while it has members)
    assert_eq!(t.setpgid(a, 0, leader), Ok(()));
    let mut left = Vec::new();
    t.group_members(a, &mut |p| left.push(p));
    assert_eq!(left, [b, grandchild]);
    // (one moved by another is told; one that moved itself has its answer)
    let c = run(&mut t, leader, flags::FORK);
    messages(&mut t);
    t.setpgid(leader, c, 0).unwrap();
    // (and the parent of either, which waits for groups)
    assert_eq!(
        messages(&mut t),
        [
            (leader, Message::Moved { child: c, pgrp: c }),
            (c, Message::Pgrp(c))
        ]
    );
}

/// POSIX.1 `setsid`: EPERM for a process group leader, or while a group or session has the number.
#[test]
fn setsid_as_posix_says() {
    let mut t = Table::new(()).unwrap();
    let (starter, leader, a) = session(&mut t);
    assert_eq!(t.setsid(leader), Err(Error::Permission));
    t.setpgid(a, 0, 0).unwrap();
    assert_eq!(t.setsid(a), Err(Error::Permission));
    let b = run(&mut t, leader, flags::FORK);
    assert_eq!(t.setsid(b), Ok(b));
    let i = t.info(b).unwrap();
    assert_eq!((i.pgid, i.sid), (b, b));
    let mut members = Vec::new();
    t.group_members(leader, &mut |p| members.push(p));
    assert_eq!(members, [leader]);
    // (the new session's orphans go where the old one's went)
    let c = run(&mut t, b, flags::FORK);
    t.exit(b, 0, &mut |_, _| {});
    settle(&mut t);
    assert_eq!(t.info(c).unwrap().ppid, starter);
}

/// An orphan is the session leader's starter's child: it is told, the orphan is told its new parent, and the starter reaps it.
#[test]
fn an_orphan_is_adopted_and_reaped_on_its_event() {
    let mut t = Table::new(()).unwrap();
    let (starter, leader, a) = session(&mut t);
    let orphan = run(&mut t, a, flags::FORK);
    let zombie = run(&mut t, a, flags::FORK);
    t.exit(zombie, 3, &mut |_, _| {});
    messages(&mut t);
    t.exit(a, 0, &mut |_, _| {});
    settle(&mut t);
    let told = messages(&mut t);
    assert!(told.contains(&(orphan, Message::Ppid(starter))), "{told:?}");
    assert!(
        told.contains(&(
            starter,
            Message::Exited {
                child: zombie,
                code: 3,
                released: false
            }
        )),
        "{told:?}"
    );
    assert!(t.reap(starter, zombie, &mut |_, _| {}));
    t.exit(orphan, 7, &mut |_, _| {});
    assert_eq!(
        messages(&mut t),
        [(
            starter,
            Message::Exited {
                child: orphan,
                code: 7,
                released: false
            }
        )]
    );
    assert!(t.reap(starter, orphan, &mut |_, _| {}));
    assert!(t.info(orphan).is_none() && t.info(zombie).is_none());
    let _ = leader;
}

/// A child's end, stop and going on are told to its parent, the later of a stop and a going on only, and each child once.
#[test]
fn a_childs_ends_stops_and_goings_on_are_told_to_its_parent() {
    let mut t = Table::new(()).unwrap();
    let p = run(&mut t, INIT, 0);
    let a = run(&mut t, p, flags::FORK);
    let b = run(&mut t, p, flags::FORK);
    assert_eq!(t.raise(a, STOP), Act::Suspend);
    assert_eq!(t.raise(b, TSTP), Act::Suspend);
    assert_eq!(t.raise(b, CONT), Act::Resume);
    assert_eq!(
        messages(&mut t),
        [
            (
                p,
                Message::Stopped {
                    child: a,
                    sig: STOP
                }
            ),
            (p, Message::Continued { child: b })
        ]
    );
    // (stopped already: no second news; SIGKILL ends it, and the end is the news)
    assert_eq!(t.raise(a, STOP), Act::Nothing);
    assert_eq!(t.raise(a, KILL), Act::Kill(-1));
    t.exit(a, -1, &mut |_, _| {});
    assert_eq!(
        messages(&mut t),
        [(
            p,
            Message::Exited {
                child: a,
                code: -1,
                released: false
            }
        )]
    );
    // (one that ignores SIGCHLD hears of the end with the entry gone)
    t.set_sets(p, 0, bit(CHLD), 0).unwrap();
    t.exit(b, 0, &mut |_, _| {});
    assert_eq!(
        messages(&mut t),
        [(
            p,
            Message::Exited {
                child: b,
                code: 0,
                released: true
            }
        )]
    );
    assert!(t.info(b).is_none());
    // (one that asked for none hears of none)
    let q = run(&mut t, INIT, 0);
    t.no_events(q);
    let c = run(&mut t, q, flags::FORK);
    t.exit(c, 0, &mut |_, _| {});
    assert_eq!(messages(&mut t), []);
    assert!(t.reap(q, c, &mut |_, _| {}));
}

/// The default action of each signal, what is kept, and what a stopped or unbound process does with it.
#[test]
fn defaults_are_applied_and_the_rest_is_kept() {
    let mut t = Table::new(()).unwrap();
    // (caught, ignored, blocked, signal, stopped before, act, owed to the connection)
    let table: &[(u64, u64, u64, u32, bool, Act, bool)] = &[
        (0, 0, 0, TERM, false, Act::Kill(SIGNALED_BASE - 15), false),
        (0, 0, 0, KILL, false, Act::Kill(-1), false),
        (0, 0, 0, STOP, false, Act::Suspend, false),
        (0, 0, 0, TSTP, false, Act::Suspend, false),
        (0, 0, 0, CONT, true, Act::Resume, false),
        (0, 0, 0, CONT, false, Act::Nothing, false),
        (0, 0, 0, CHLD, false, Act::Nothing, false),
        (0, 0, 0, WINCH, false, Act::Nothing, false),
        (0, bit(TERM), 0, TERM, false, Act::Nothing, false),
        (bit(TERM), 0, 0, TERM, false, Act::Nothing, true),
        (0, 0, bit(TERM), TERM, false, Act::Nothing, true),
        (0, bit(TERM), bit(TERM), TERM, false, Act::Nothing, true),
        (bit(CONT), 0, 0, CONT, true, Act::Resume, true),
        (bit(TSTP), 0, 0, TSTP, false, Act::Nothing, true),
        (
            bit(KILL) | bit(STOP),
            bit(KILL),
            bit(KILL),
            KILL,
            false,
            Act::Kill(-1),
            false,
        ),
        // (a stopped process: SIGKILL ends it, a default end waits for SIGCONT, a caught one is queued)
        (0, 0, 0, KILL, true, Act::Kill(-1), false),
        (0, 0, 0, TERM, true, Act::Nothing, false),
        (bit(TERM), 0, 0, TERM, true, Act::Nothing, true),
    ];
    for (n, &(caught, ignored, blocked, sig, stopped, act, owed)) in table.iter().enumerate() {
        let p = run(&mut t, INIT, 0);
        t.set_sets(p, caught, ignored, blocked).unwrap();
        if stopped {
            assert_eq!(t.raise(p, STOP), Act::Suspend);
        }
        assert_eq!(t.raise(p, sig), act, "row {n}");
        let got = messages(&mut t).contains(&(p, Message::Signal(sig)));
        assert_eq!(got, owed, "row {n}");
    }
    // the default end kept while stopped is applied when it goes on
    let p = run(&mut t, INIT, 0);
    assert_eq!(t.raise(p, STOP), Act::Suspend);
    assert_eq!(t.raise(p, TERM), Act::Nothing);
    assert_eq!(t.held(p), None);
    assert_eq!(t.raise(p, CONT), Act::Resume);
    assert_eq!(t.held(p), Some(Act::Kill(SIGNALED_BASE - 15)));
    assert_eq!(t.held(p), None);
}

/// What is sent before the process is bound is applied or delivered when it is: nothing is dropped.
#[test]
fn signals_to_a_reservation_are_not_dropped() {
    let mut t = Table::new(()).unwrap();
    let p = run(&mut t, INIT, 0);
    t.set_sets(p, bit(INT), 0, 0).unwrap();
    let forked = t.reserve(p, flags::FORK, ()).unwrap();
    assert_eq!(t.raise(forked, INT), Act::Nothing);
    assert_eq!(t.raise(forked, TERM), Act::Nothing);
    assert_eq!(messages(&mut t), []);
    t.bind(forked).unwrap();
    assert_eq!(t.held(forked), Some(Act::Kill(SIGNALED_BASE - 15)));
    assert_eq!(t.held(forked), None);
    assert_eq!(messages(&mut t), [(forked, Message::Signal(INT))]);
    for (sig, act) in [(KILL, Act::Kill(-1)), (STOP, Act::Suspend)] {
        let q = t.reserve(p, 0, ()).unwrap();
        assert_eq!(t.raise(q, sig), Act::Nothing);
        t.bind(q).unwrap();
        assert_eq!(t.held(q), Some(act));
        assert_eq!(t.held(q), None);
    }
}

/// A process that waits for a child as its `exec` hands on what is sent to it, `SIGKILL` too, down a chain; only for its own child.
#[test]
fn signals_to_a_stand_in_reach_the_child() {
    let mut t = Table::new(()).unwrap();
    let p = run(&mut t, INIT, 0);
    let a = run(&mut t, p, flags::FORK);
    let b = run(&mut t, a, 0);
    let c = run(&mut t, b, 0);
    assert_eq!(t.forward(p, b), Err(Error::NoProcess));
    t.forward(a, b).unwrap();
    t.forward(b, c).unwrap();
    assert_eq!(t.destination(a), c);
    assert_eq!(t.signal(p, a, KILL).unwrap().1, Act::Kill(-1));
    // (what can be caught is the child's alone; what cannot reaches the process named too: no program makes itself immune)
    assert_eq!(
        (t.raise(a, TERM), t.raise(b, TERM)),
        (Act::Nothing, Act::Nothing)
    );
    assert_eq!(t.raise(a, KILL), Act::Kill(-1));
    t.exit(c, 0, &mut |_, _| {});
    assert_eq!(t.destination(a), b);
}

/// A signal stays pending until the holder of the connection says it has it; one sent again meanwhile is delivered again; a full
/// connection is offered nothing until it has room, and nothing is lost.
#[test]
fn a_signal_is_pending_until_acknowledged() {
    let mut t = Table::new(()).unwrap();
    let p = run(&mut t, INIT, 0);
    t.set_sets(p, bit(INT) | bit(TERM), 0, 0).unwrap();
    for _ in 0..1000 {
        t.raise(p, INT);
        t.raise(p, TERM);
    }
    assert_eq!(
        messages(&mut t),
        [(p, Message::Signal(INT)), (p, Message::Signal(TERM))]
    );
    t.raise(p, INT);
    t.ack(p, bit(INT) | bit(TERM));
    assert_eq!(messages(&mut t), [(p, Message::Signal(INT))]);
    t.ack(p, bit(INT));
    assert_eq!(messages(&mut t), []);
    assert_eq!(t.info(p).unwrap().pending, 0);
    t.raise(p, TERM);
    let (q, m) = t.next_message().unwrap();
    t.blocked(q);
    t.raise(p, INT);
    assert_eq!(t.next_message(), None);
    t.writable(p);
    assert_eq!(messages(&mut t), [(p, Message::Signal(INT)), (p, m)]);
}

/// A shell hears when a child starts or stops handling SIGINT.
#[test]
fn a_watching_parent_hears_who_handles_sigint() {
    let mut t = Table::new(()).unwrap();
    let sh = run(&mut t, INIT, 0);
    t.no_events(sh);
    let a = run(&mut t, sh, flags::WATCH_INT);
    let told = |handled| [(sh, Message::Int { child: a, handled })];
    t.set_sets(a, bit(INT), 0, 0).unwrap();
    assert_eq!(messages(&mut t), told(true));
    t.set_sets(a, bit(INT), 0, bit(TERM)).unwrap();
    assert_eq!(messages(&mut t), []);
    t.set_sets(a, 0, 0, 0).unwrap();
    assert_eq!(messages(&mut t), told(false));
}

fn crowd(t: &mut Table<()>, n: usize) -> Vec<Pid> {
    let leader = run(t, INIT, flags::NEW_SESSION | flags::NEW_SCOPE);
    let mut v = vec![leader];
    v.extend((1..n).map(|_| run(t, leader, flags::FORK)));
    v
}

fn turn(t: &Table<()>, target: Target, after: Pid, max: usize) -> (Vec<Pid>, Option<Pid>) {
    let mut v = Vec::new();
    let next = t.walk(target, after, max, &mut |p| v.push(p));
    (v, next)
}

/// A walk in turns reaches each member that was there all along exactly once, whatever leaves or joins between the turns.
#[test]
fn a_walk_in_turns_is_exact_under_churn() {
    let mut t = Table::new(()).unwrap();
    let all = crowd(&mut t, 1000);
    let leader = all[0];
    let scope = t.info(leader).unwrap().scope;
    for target in [Target::Group(leader), Target::Scope(scope)] {
        let mut reached = Vec::new();
        let mut after = 0;
        let mut gone = Vec::new();
        loop {
            let (v, next) = turn(&t, target, after, 64);
            assert!(v.len() <= 64);
            // the last one reached leaves, and so does one not yet reached
            for &p in [v.last(), all.iter().rev().find(|p| t.info(**p).is_some())]
                .into_iter()
                .flatten()
            {
                if p != leader && t.info(p).is_some() {
                    t.exit(p, 0, &mut |_, _| {});
                    t.reap(leader, p, &mut |_, _| {});
                    gone.push(p);
                }
            }
            run(&mut t, leader, flags::FORK);
            reached.extend(v);
            match next {
                Some(c) => after = c,
                None => break,
            }
            if reached.len() > 2500 {
                panic!("the walk does not end");
            }
        }
        let mut seen = std::collections::BTreeSet::new();
        assert!(reached.iter().all(|p| seen.insert(*p)), "one twice");
        for &p in all.iter().filter(|p| t.info(**p).is_some()) {
            assert!(seen.contains(&p), "{p} was not reached");
        }
    }
}

/// A signal to a group of 3 among 100,000 processes touches 3 entries' worth of work, as among 10.
#[test]
fn a_signal_to_a_small_group_does_not_look_at_the_rest() {
    let cost = |n: usize| {
        let mut t = Table::new(()).unwrap();
        let all = crowd(&mut t, n);
        let g = run(&mut t, all[0], flags::FORK);
        t.setpgid(g, 0, 0).unwrap();
        for _ in 0..2 {
            let p = run(&mut t, g, flags::FORK);
            assert_eq!(t.info(p).unwrap().pgid, g);
        }
        let w = t.work();
        let (v, next) = turn(&t, Target::Group(g), 0, 256);
        assert_eq!((v.len(), next), (3, None));
        for p in v {
            t.raise(p, TERM);
        }
        t.work() - w
    };
    assert_eq!(cost(10), cost(100_000));
}

/// A group of 10,000 is walked in turns of 256.
#[test]
fn a_large_group_is_walked_in_turns() {
    let mut t = Table::new(()).unwrap();
    let all = crowd(&mut t, 10_000);
    let (mut after, mut turns, mut n) = (0, 0, 0);
    loop {
        let w = t.work();
        let (v, next) = turn(&t, Target::Group(all[0]), after, 256);
        assert!(t.work() - w <= 256);
        turns += 1;
        n += v.len();
        match next {
            Some(c) => after = c,
            None => break,
        }
    }
    assert_eq!((turns, n), (40, 10_000));
}

/// A program in a scope of its own can neither join nor probe for a group made outside it, and is told no number of one.
#[test]
fn a_group_outside_the_scope_is_not_there() {
    let mut t = Table::new(()).unwrap();
    let (_, shell, job) = session(&mut t);
    t.setpgid(shell, job, 0).unwrap();
    let boxed = run(&mut t, shell, flags::NEW_SCOPE);
    // (the same refusal as for a number no group has)
    assert_eq!(t.setpgid(boxed, 0, job), Err(Error::Permission));
    assert_eq!(t.setpgid(boxed, 0, 3999), Err(Error::Permission));
    assert_eq!(t.groups_of(boxed, boxed), (0, 0));
    assert_eq!(t.groups_of(shell, boxed).1, shell);
    // (its own group, and those nested in it, it has)
    assert_eq!(t.setpgid(boxed, 0, 0), Ok(()));
    assert_eq!(t.groups_of(boxed, boxed).0, boxed);
    assert_eq!(t.setpgid(shell, job, boxed), Ok(()));
}

/// An `exec`: what was pending for the old image is the new program's, and `SIGCONT` to the one named does not run the old one's handler.
#[test]
fn pending_signals_go_with_an_exec() {
    let mut t = Table::new(()).unwrap();
    let p = run(&mut t, INIT, 0);
    let a = run(&mut t, p, flags::FORK);
    t.set_sets(a, bit(CONT), 0, bit(TERM)).unwrap();
    let b = run(&mut t, a, 0);
    t.set_sets(b, 0, 0, bit(TERM)).unwrap();
    assert_eq!(t.raise(a, TERM), Act::Nothing);
    assert_eq!(t.forward(a, b), Ok(bit(TERM)));
    assert_eq!(t.info(a).unwrap().pending & bit(TERM), 0);
    // (one already written to the old image is its to pass on, not the server's too)
    let e = run(&mut t, p, flags::FORK);
    t.set_sets(e, bit(INT), 0, 0).unwrap();
    let f = run(&mut t, e, 0);
    t.raise(e, INT);
    messages(&mut t);
    assert_eq!(t.forward(e, f), Ok(0));
    assert_ne!(t.info(e).unwrap().pending & bit(INT), 0);
    t.stopped(a, true);
    assert_eq!(t.raise(a, CONT), Act::Resume);
    assert_eq!(t.info(a).unwrap().pending & bit(CONT), 0);
}
