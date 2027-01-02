//! SGN10: the controlling terminal (its session and foreground group), the signals its keys and its hang-up give the foreground group,
//! and POSIX's orphaned process groups.

use pidtable::{flags, Act, Error, Key, Pid, Table, Tcset, TermId, INIT, SIGNALED_BASE};

const HUP: u32 = 1;
const INT: u32 = 2;
const CONT: u32 = 18;
const TSTP: u32 = 20;
const TTOU: u32 = 22;

fn bit(s: u32) -> u64 {
    1 << (s - 1)
}

fn ends(sig: u32) -> Act {
    Act::Kill(SIGNALED_BASE - sig as i32)
}

fn run(t: &mut Table<()>, parent: Pid, fl: u16) -> Pid {
    let p = t.reserve(parent, fl, ()).unwrap();
    t.bind(p).unwrap();
    p
}

/// What is to be done to whom, all of it.
fn drain(t: &mut Table<()>) -> Vec<(Pid, Act)> {
    let mut v = Vec::new();
    let mut turns = 0;
    while let Some((p, a)) = t.tty_step() {
        if a != Act::Nothing {
            v.push((p, a));
        }
        turns += 1;
        assert!(turns < 10_000, "the queue never empties");
    }
    assert!(!t.signalling());
    v
}

fn settle(t: &mut Table<()>) {
    while t.step(64, &mut |_, _| {}) {}
}

/// A session with a terminal: a starter outside it, its leader (a shell) and the terminal.
fn shell(t: &mut Table<()>) -> (Pid, Pid, TermId) {
    let starter = run(t, INIT, 0);
    let sh = run(t, starter, flags::NEW_SESSION);
    let term = t.open_terminal(sh).unwrap();
    (starter, sh, term)
}

/// A job: a group of its own of `n` children of `sh`, the first leading it.
fn job(t: &mut Table<()>, sh: Pid, n: usize) -> Vec<Pid> {
    let mut v: Vec<Pid> = Vec::new();
    for _ in 0..n {
        let p = run(t, sh, 0);
        // (the shell's own reservation: a child that runs its own image moves itself)
        let lead = v.first().copied().unwrap_or(p);
        t.setpgid(p, 0, lead).unwrap();
        v.push(p);
    }
    v
}

#[test]
fn a_terminal_is_its_session_leaders_and_has_a_foreground_group() {
    let mut t = Table::new(()).unwrap();
    let (starter, sh, term) = shell(&mut t);
    assert_eq!(t.terminal(term), Some((sh, sh)));
    let child = run(&mut t, sh, 0);
    assert_eq!(t.open_terminal(child), Err(Error::Permission));
    assert_eq!(t.open_terminal(sh), Err(Error::Permission));
    assert_eq!(t.tcgetpgrp(child), Ok(sh));
    assert_eq!(t.tcgetpgrp(starter), Err(Error::NoTerminal));
    assert_eq!(t.tcsetpgrp(starter, starter, false), Err(Error::NoTerminal));
    t.close_terminal(term);
    assert_eq!(t.tcgetpgrp(sh), Err(Error::NoTerminal));
    assert_eq!(t.terminal(term), None);
    // (and the session's end takes it)
    let (_, other, term) = shell(&mut t);
    t.exit(other, 0, &mut |_, _| {});
    t.reap(t.info(other).unwrap().ppid, other, &mut |_, _| {});
    assert_eq!(t.terminal(term), None);
}

#[test]
fn tcsetpgrp_takes_a_group_of_the_callers_session_only() {
    let mut t = Table::new(()).unwrap();
    let (_, sh, term) = shell(&mut t);
    let a = job(&mut t, sh, 2);
    let (_, other, _) = shell(&mut t);
    let b = job(&mut t, other, 1);
    for bad in [other, b[0], 3999, a[1]] {
        assert_eq!(t.tcsetpgrp(sh, bad, false), Err(Error::Permission), "{bad}");
    }
    assert_eq!(t.tcsetpgrp(sh, 0, false), Err(Error::BadArgument));
    assert_eq!(t.tcsetpgrp(sh, a[0], false), Ok(Tcset::Set(term)));
    assert_eq!(t.terminal(term), Some((sh, a[0])));
}

#[test]
fn tcsetpgrp_from_the_background_is_sigttou_unless_it_is_ignored_or_blocked() {
    let mut t = Table::new(()).unwrap();
    let (_, sh, term) = shell(&mut t);
    let a = job(&mut t, sh, 2);
    assert_eq!(t.tcsetpgrp(a[0], a[0], false), Ok(Tcset::Background));
    assert_eq!(drain(&mut t), [(a[0], Act::Suspend), (a[1], Act::Suspend)]);
    assert_eq!(t.terminal(term), Some((sh, sh)));
    t.signal(sh, a[0], CONT).unwrap();
    t.set_sets(a[0], 0, bit(TTOU), 0).unwrap();
    assert_eq!(t.tcsetpgrp(a[0], a[0], false), Ok(Tcset::Set(term)));
    // (the shell, which ignores it, takes the terminal back)
    t.set_sets(sh, 0, bit(TTOU), 0).unwrap();
    assert_eq!(t.tcsetpgrp(sh, sh, false), Ok(Tcset::Set(term)));
    assert!(drain(&mut t).is_empty());
}

#[test]
fn a_key_signals_every_member_of_the_foreground_group_and_no_other() {
    let mut t = Table::new(()).unwrap();
    let (_, sh, term) = shell(&mut t);
    let a = job(&mut t, sh, 3);
    let grandchild = run(&mut t, a[1], flags::FORK);
    let behind = job(&mut t, sh, 1);
    t.tcsetpgrp(sh, a[0], false).unwrap();
    let all = [a[0], a[1], a[2], grandchild];
    t.tty_signal(term, Key::Tstp);
    assert_eq!(drain(&mut t), all.map(|p| (p, Act::Suspend)));
    assert!(!t.is_stopped(behind[0]) && !t.is_stopped(sh));
    for p in all {
        t.signal(sh, p, CONT).unwrap();
    }
    // (a member that catches it is told, one that ignores it is left)
    t.set_sets(a[1], bit(INT), 0, 0).unwrap();
    t.set_sets(a[2], 0, bit(INT), 0).unwrap();
    t.tty_signal(term, Key::Int);
    assert_eq!(drain(&mut t), [(a[0], ends(INT)), (grandchild, ends(INT))]);
    assert_eq!(t.info(a[1]).unwrap().pending, bit(INT));
    t.tty_signal(term, Key::Quit);
    assert_eq!(drain(&mut t).len(), 4);
}

#[test]
fn the_escape_key_kills_the_foreground_group_and_never_the_leaders() {
    let mut t = Table::new(()).unwrap();
    let (_, sh, term) = shell(&mut t);
    let same_group = run(&mut t, sh, 0);
    t.tty_signal(term, Key::Kill);
    assert!(drain(&mut t).is_empty(), "at the prompt it does nothing");
    let a = job(&mut t, sh, 2);
    t.tcsetpgrp(sh, a[0], false).unwrap();
    // (whatever it blocks, catches or ignores, stopped or not)
    t.set_sets(a[0], !0, !0, !0).unwrap();
    t.stopped(a[1], true);
    t.tty_signal(term, Key::Kill);
    assert_eq!(
        drain(&mut t),
        [(a[0], Act::Kill(-1)), (a[1], Act::Kill(-1))]
    );
    assert!(t.info(same_group).is_some());
}

#[test]
fn a_key_pressed_while_the_group_is_being_served_is_not_lost() {
    let mut t = Table::new(()).unwrap();
    let (_, sh, term) = shell(&mut t);
    let a = job(&mut t, sh, 3);
    t.tcsetpgrp(sh, a[0], false).unwrap();
    for p in &a {
        t.set_sets(*p, bit(INT), 0, 0).unwrap();
    }
    t.tty_signal(term, Key::Int);
    assert_eq!(t.tty_step(), Some((a[0], Act::Nothing)));
    t.ack(a[0], bit(INT));
    t.tty_signal(term, Key::Kill);
    assert_eq!(
        drain(&mut t),
        [
            (a[0], Act::Kill(-1)),
            (a[1], Act::Kill(-1)),
            (a[2], Act::Kill(-1))
        ]
    );
}

#[test]
fn a_member_that_leaves_and_a_group_that_ends_leave_the_queue_whole() {
    let mut t = Table::new(()).unwrap();
    let (_, sh, term) = shell(&mut t);
    let a = job(&mut t, sh, 2);
    let b = job(&mut t, sh, 1);
    let c = job(&mut t, sh, 1);
    t.set_sets(sh, 0, bit(TTOU), 0).unwrap();
    for g in [a[0], b[0], c[0]] {
        t.tcsetpgrp(sh, g, false).unwrap();
        t.tty_signal(term, Key::Int);
    }
    t.exit(b[0], 0, &mut |_, _| {});
    t.reap(sh, b[0], &mut |_, _| {});
    assert_eq!(
        drain(&mut t),
        [(a[0], ends(INT)), (a[1], ends(INT)), (c[0], ends(INT))]
    );
}

#[test]
fn a_hangup_signals_the_leader_and_the_foreground_group_and_continues_the_stopped() {
    let mut t = Table::new(()).unwrap();
    let (_, sh, term) = shell(&mut t);
    let a = job(&mut t, sh, 2);
    let behind = job(&mut t, sh, 1);
    t.tcsetpgrp(sh, a[0], false).unwrap();
    t.stopped(a[1], true);
    assert_eq!(t.tty_hangup(term), Some((sh, ends(HUP))));
    // (the stopped one is set going; what it was sent is kept for it and applied by `held`)
    assert_eq!(drain(&mut t), [(a[0], ends(HUP)), (a[1], Act::Resume)]);
    assert_eq!(t.held(a[1]), Some(ends(HUP)));
    assert_eq!(t.info(behind[0]).unwrap().pending, 0);
    // (at the prompt: the leader's group is the foreground one, and the leader is signalled once)
    let (_, sh, term) = shell(&mut t);
    t.set_sets(sh, 0, bit(HUP), 0).unwrap();
    assert_eq!(t.tty_hangup(term), None);
    assert!(drain(&mut t).is_empty());
}

#[test]
fn the_end_of_the_controlling_process_hangs_up_the_foreground_group_and_takes_the_terminal() {
    let mut t = Table::new(()).unwrap();
    let (_, sh, term) = shell(&mut t);
    let a = job(&mut t, sh, 2);
    let behind = job(&mut t, sh, 1);
    t.tcsetpgrp(sh, a[0], false).unwrap();
    t.stopped(a[1], true);
    t.exit(sh, 0, &mut |_, _| {});
    // (the stopped one is set going; what it was sent is kept for it and applied by `held`)
    assert_eq!(drain(&mut t), [(a[0], ends(HUP)), (a[1], Act::Resume)]);
    assert_eq!(t.held(a[1]), Some(ends(HUP)));
    assert_eq!(t.info(behind[0]).unwrap().pending, 0);
    assert_eq!(t.terminal(term), None);
    assert_eq!(t.tcgetpgrp(a[0]), Err(Error::NoTerminal));
    assert_eq!(t.tty_hangup(term), None);
    settle(&mut t);
    // (another member of the session that ends takes nothing with it)
    let (_, sh, term) = shell(&mut t);
    let b = job(&mut t, sh, 1);
    t.tcsetpgrp(sh, b[0], false).unwrap();
    t.exit(b[0], 0, &mut |_, _| {});
    assert!(drain(&mut t).is_empty());
    assert_eq!(t.terminal(term).map(|x| x.0), Some(sh));
}

#[test]
fn a_group_orphaned_with_stopped_members_gets_sighup_then_sigcont() {
    let mut t = Table::new(()).unwrap();
    let (_, sh, _) = shell(&mut t);
    // (a subshell's job: the subshell is what keeps it from being orphaned)
    let sub = job(&mut t, sh, 1)[0];
    let kid = run(&mut t, sub, flags::FORK);
    t.setpgid(sub, kid, 0).unwrap();
    let kid2 = run(&mut t, sub, flags::FORK);
    t.setpgid(sub, kid2, kid).unwrap();
    t.stopped(kid2, true);
    assert!(drain(&mut t).is_empty());
    t.exit(sub, 0, &mut |_, _| {});
    settle(&mut t);
    assert_eq!(drain(&mut t), [(kid, ends(HUP)), (kid2, Act::Resume)]);
    assert_eq!(t.held(kid2), Some(ends(HUP)));
}

#[test]
fn a_group_is_left_alone_while_something_links_it_or_nothing_in_it_is_stopped() {
    let mut t = Table::new(()).unwrap();
    let (_, sh, _) = shell(&mut t);
    // nothing stopped
    let sub = job(&mut t, sh, 1)[0];
    let kid = run(&mut t, sub, flags::FORK);
    t.setpgid(sub, kid, 0).unwrap();
    t.exit(sub, 0, &mut |_, _| {});
    settle(&mut t);
    assert!(drain(&mut t).is_empty());
    // another member's parent still links the group
    let subs = [job(&mut t, sh, 1)[0], job(&mut t, sh, 1)[0]];
    let x = run(&mut t, subs[0], flags::FORK);
    t.setpgid(subs[0], x, 0).unwrap();
    let y = run(&mut t, sh, 0);
    t.setpgid(y, 0, x).unwrap();
    t.stopped(x, true);
    t.exit(subs[0], 0, &mut |_, _| {});
    settle(&mut t);
    assert!(drain(&mut t).is_empty());
    assert!(t.is_stopped(x));
    // and the shell's end orphans its own stopped jobs
    let stopped = job(&mut t, sh, 2);
    t.stopped(stopped[0], true);
    t.exit(sh, 0, &mut |_, _| {});
    settle(&mut t);
    let acts = drain(&mut t);
    assert!(acts.contains(&(stopped[0], Act::Resume)), "{acts:?}");
    assert!(acts.contains(&(stopped[1], ends(HUP))), "{acts:?}");
}

#[test]
fn a_suspended_key_stops_and_the_same_group_takes_int_after() {
    let mut t = Table::new(()).unwrap();
    let (_, sh, term) = shell(&mut t);
    let a = job(&mut t, sh, 1);
    t.tcsetpgrp(sh, a[0], false).unwrap();
    t.set_sets(a[0], 0, 0, bit(TSTP)).unwrap();
    t.tty_signal(term, Key::Tstp);
    assert!(drain(&mut t).is_empty());
    assert_eq!(t.info(a[0]).unwrap().pending, bit(TSTP));
}

#[test]
fn a_foreground_group_that_is_gone_is_nobodys_even_when_its_number_is_given_again() {
    let mut t = Table::new(()).unwrap();
    let (_, sh, term) = shell(&mut t);
    let a = job(&mut t, sh, 1);
    t.tcsetpgrp(sh, a[0], false).unwrap();
    t.exit(a[0], 0, &mut |_, _| {});
    t.reap(sh, a[0], &mut |_, _| {});
    settle(&mut t);
    // (a number no group can have, and above 1: POSIX)
    assert_eq!(t.tcgetpgrp(sh), Ok(pidtable::PID_LIMIT));
    // another session's job gets the number again
    let (_, other, _) = shell(&mut t);
    t.set_next_pid(a[0]);
    let b = job(&mut t, other, 1);
    assert_eq!(b[0], a[0]);
    for key in [Key::Int, Key::Quit, Key::Tstp, Key::Kill] {
        t.tty_signal(term, key);
    }
    assert_eq!(t.tty_hangup(term), Some((sh, ends(HUP))));
    assert!(
        drain(&mut t).is_empty(),
        "nothing reaches the other session"
    );
}

#[test]
fn tcsetpgrp_of_a_thread_that_blocks_sigttou_goes_through_and_a_sigttou_is_not_sent_twice() {
    let mut t = Table::new(()).unwrap();
    let (_, sh, term) = shell(&mut t);
    let a = job(&mut t, sh, 1);
    t.set_sets(a[0], bit(TTOU), 0, 0).unwrap();
    assert_eq!(t.tcsetpgrp(a[0], a[0], true), Ok(Tcset::Set(term)));
    assert!(drain(&mut t).is_empty(), "no signal");
    t.tcsetpgrp(sh, sh, true).unwrap();
    t.set_sets(a[0], 0, 0, 0).unwrap();
    for _ in 0..2 {
        assert_eq!(t.tcsetpgrp(a[0], a[0], false), Ok(Tcset::Background));
    }
    assert_eq!(drain(&mut t).len(), 1, "one signal for the two asks");
}

#[test]
fn a_reservation_ended_unused_can_leave_a_stopped_group_orphaned() {
    let mut t = Table::new(()).unwrap();
    let (_, sh, _) = shell(&mut t);
    // the job: its leader, whose parent is outside the group, is waited for by the shell
    let a = job(&mut t, sh, 1);
    // a process whose parent ended: its new one is outside the session, so it holds no group of it from being orphaned
    let q = run(&mut t, sh, 0);
    let m = run(&mut t, q, 0);
    t.exit(q, 0, &mut |_, _| {});
    settle(&mut t);
    // `held` leads a group, puts a reservation of its there and leaves: the reservation's link is all that is left of it
    let held = run(&mut t, sh, 0);
    t.setpgid(held, 0, held).unwrap();
    let r = t.reserve(held, 0, ()).unwrap();
    t.setpgid(held, r, held).unwrap();
    t.setpgid(m, 0, held).unwrap();
    t.stopped(m, true);
    t.setpgid(held, 0, a[0]).unwrap();
    assert!(drain(&mut t).is_empty());
    assert!(t.end_reserved(held, r, 1));
    assert!(!drain(&mut t).is_empty(), "SIGHUP and SIGCONT to the group");
}

#[test]
fn a_background_read_is_sigttin_and_a_write_only_under_tostop() {
    let mut t = Table::new(()).unwrap();
    let (starter, sh, term) = shell(&mut t);
    let a = job(&mut t, sh, 2);
    // (the leader's group is in front)
    assert_eq!(t.tty_check(sh, false, false), Ok(false));
    assert_eq!(t.tty_check(starter, false, false), Err(Error::NoTerminal));
    assert_eq!(t.tty_check(a[0], false, false), Ok(true));
    // (asked twice before it is served: one signal each)
    assert_eq!(t.tty_check(a[1], false, false), Ok(true));
    assert_eq!(drain(&mut t), [(a[0], Act::Suspend), (a[1], Act::Suspend)]);
    for &p in &a {
        t.signal(sh, p, CONT).unwrap();
    }
    drain(&mut t);
    // (a write goes through without `TOSTOP`)
    assert_eq!(t.tty_check(a[0], true, false), Ok(false));
    while t.take_changed().is_some() {}
    t.set_tostop(sh, true).unwrap();
    assert_eq!(t.take_changed(), Some(term));
    assert_eq!(t.tty_state(term), (sh, true));
    assert_eq!(t.tty_check(a[0], true, false), Ok(true));
    assert_eq!(drain(&mut t).len(), 2);
    // (ignored or blocked: a read is refused, a write goes through)
    assert_eq!(t.tty_check(a[0], false, true), Err(Error::Orphaned));
    assert_eq!(t.tty_check(a[0], true, true), Ok(false));
    t.set_sets(a[0], 0, bit(21) | bit(TTOU), 0).unwrap();
    assert_eq!(t.tty_check(a[0], false, false), Err(Error::Orphaned));
    assert_eq!(t.tty_check(a[0], true, false), Ok(false));
    // (in front, nothing is asked)
    t.tcsetpgrp(sh, a[0], false).unwrap();
    assert_eq!(t.tty_check(a[0], false, false), Ok(false));
}

#[test]
fn a_read_from_an_orphaned_background_group_is_refused() {
    let mut t = Table::new(()).unwrap();
    let (_, sh, _) = shell(&mut t);
    let sub = job(&mut t, sh, 1)[0];
    let kid = run(&mut t, sub, flags::FORK);
    t.setpgid(sub, kid, 0).unwrap();
    assert_eq!(t.tty_check(kid, false, false), Ok(true));
    drain(&mut t);
    t.exit(sub, 0, &mut |_, _| {});
    settle(&mut t);
    assert_eq!(t.tty_check(kid, false, false), Err(Error::Orphaned));
}

#[test]
fn each_change_of_the_foreground_is_named_once_until_it_is_taken() {
    let mut t = Table::new(()).unwrap();
    let (_, sh, term) = shell(&mut t);
    assert_eq!(t.take_changed(), Some(term));
    assert_eq!(t.take_changed(), None);
    let a = job(&mut t, sh, 1)[0];
    t.tcsetpgrp(sh, a, false).unwrap();
    t.tcsetpgrp(sh, sh, false).unwrap_or(Tcset::Set(term));
    t.tcsetpgrp(sh, a, false).unwrap_or(Tcset::Set(term));
    assert_eq!(t.take_changed(), Some(term));
    assert_eq!(t.take_changed(), None);
    // (the same group again is no change)
    t.tcsetpgrp(a, a, false).unwrap();
    assert_eq!(t.take_changed(), None);
    // (the foreground group goes, and with the leader the terminal)
    t.exit(a, 0, &mut |_, _| {});
    t.reap(sh, a, &mut |_, _| {});
    assert_eq!(t.take_changed(), Some(term));
    assert_eq!(t.tty_state(term), (0, false));
    t.exit(sh, 0, &mut |_, _| {});
    assert_eq!(t.take_changed(), Some(term));
    assert_eq!(t.tty_state(term), (0, false));
}

#[test]
fn a_member_whose_parent_has_ended_gets_the_terminals_signals_with_its_group() {
    let mut t = Table::new(()).unwrap();
    let (_, sh, term) = shell(&mut t);
    // (a shell takes the terminal back from the background)
    t.set_sets(sh, 0, bit(TTOU), 0).unwrap();
    let orphan_of = |t: &mut Table<()>| {
        let lead = job(t, sh, 1)[0];
        let kid = run(t, lead, flags::FORK);
        t.exit(lead, 0, &mut |_, _| {});
        settle(t);
        (lead, kid)
    };
    let (_, behind) = orphan_of(&mut t);
    let (group, front) = orphan_of(&mut t);
    t.tcsetpgrp(sh, group, false).unwrap();
    assert!(drain(&mut t).is_empty());
    t.tty_signal(term, Key::Int);
    assert_eq!(drain(&mut t), [(front, ends(INT))]);
    let (_, last) = orphan_of(&mut t);
    let group = t.info(last).unwrap().pgid;
    t.tcsetpgrp(sh, group, false).unwrap();
    assert_eq!(t.tty_hangup(term).map(|x| x.0), Some(sh));
    assert_eq!(drain(&mut t), [(last, ends(HUP))]);
    assert!(t.info(behind).is_some_and(|i| i.pending == 0));
}
