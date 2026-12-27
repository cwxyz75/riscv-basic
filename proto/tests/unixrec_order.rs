//! OQ7 (OD465, OD467; audit findings 1 and 2; Fable's review of #1537): the commit, trim and read order of `unixd`'s record, as a model whose actors take **one step at a time** in every
//! order: the claimants (granted in turn, each killed before any one of its steps), a reader that walks `R`'s queue with a serial cursor in separate calls (a select, then the duplicate of
//! its handle, which a trim may have taken meanwhile: the kernel then answers 0 for the handle), and a watcher that reads the change bit, binds the one that is down and looks at the
//! state. The state graph is explored exhaustively (visited states are not repeated).
//!
//! The protocol is `proto::unixrec`'s: the **server's commit is one act** (park the message behind the old one, raise the version, flip the change bit); a claimant trims (look at the
//! front, take it if `trim_takes`) and then commits; a message taken closes its handle; the reader takes the **last** message it can use, **skips** a message whose handle is gone, and
//! walks again when it found none.
//!
//! Checked at every state: the queue's versions rise and its last is the server's version (the newest state is never taken out), and at the end of every run: the reader returned a
//! state no older than the server's version when it began and never failed, and a watcher that looked before a commit was woken by a bit that rose after it bound. One negative control
//! for each property: a trim that takes the claim's own version, a reader that does not skip a gone handle, a reader of the front message, and a flip that is the holder's step.
use proto::unixrec::trim_takes;
use std::collections::HashSet;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Flip {
    /// The flip is the server's, in the commit.
    Server,
    /// The flip is a step of the committing holder, after its commit (the design of the first draft: a holder killed between the two loses it).
    Holder,
}

#[derive(Clone, Copy)]
struct Cfg {
    trim: fn(u64, u64) -> bool,
    skip_gone: bool,
    reader_front: bool,
    flip: Flip,
}

/// The walks the library makes before it gives up (`libc::unixrec::WALKS`).
const WALKS: u32 = 4;

const GOOD: Cfg = Cfg {
    trim: trim_takes,
    skip_gone: true,
    reader_front: false,
    flip: Flip::Server,
};

#[derive(Clone, PartialEq, Eq, Hash)]
struct Msg {
    serial: u64,
    ver: u64,
}

#[derive(Clone, PartialEq, Eq, Hash)]
struct World {
    ver: u64,
    next_serial: u64,
    bit_a: bool,
    queue: Vec<Msg>,
}

impl World {
    fn new(leftover: bool) -> World {
        let mut w = World {
            ver: 1,
            next_serial: 1,
            bit_a: false,
            queue: vec![],
        };
        w.park();
        if leftover {
            w.park();
        }
        w
    }
    fn park(&mut self) {
        // (the first message is version 1; a commit raises the version)
        if self.next_serial > 1 {
            self.ver += 1;
        }
        self.queue.push(Msg {
            serial: self.next_serial,
            ver: self.ver,
        });
        self.next_serial += 1;
    }
}

#[derive(Clone, PartialEq, Eq, Hash)]
enum Cl {
    Start,
    Look(u64),
    Take(u64),
    Commit,
    Flip,
    Done,
}

#[derive(Clone, PartialEq, Eq, Hash)]
enum Rd {
    Begin,
    Select { from: u64 },
    Dup { serial: u64, ver: u64 },
    Done,
}

#[derive(Clone, PartialEq, Eq, Hash)]
struct State {
    w: World,
    cur: usize,
    cl: Cl,
    steps: usize,
    kills: [usize; 2],
    rd: Rd,
    start_ver: u64,
    last: Option<u64>,
    /// The last message the walk looked at was one it could not use (its handle was gone).
    bad_last: bool,
    from: u64,
    attempts: u32,
    result: Option<Result<u64, String>>,
    // the watcher: 0 not begun, 1 bound, 2 looked
    wt: u8,
    bound_a: bool,
    seen: u64,
    woken: bool,
}

fn toggle(s: &mut State) {
    s.w.bit_a = !s.w.bit_a;
    if s.wt >= 1 && s.w.bit_a == s.bound_a {
        s.woken = true;
    }
}

fn step_claimant(s: &mut State, c: Cfg) {
    if s.cl != Cl::Start && s.cl != Cl::Done {
        // (killed before this step?)
        if s.steps == s.kills[s.cur] {
            s.cl = Cl::Done;
        }
    }
    match s.cl.clone() {
        Cl::Start => s.cl = Cl::Look(s.w.ver),
        Cl::Look(v) => {
            s.steps += 1;
            s.cl = match s.w.queue.first() {
                Some(m) if (c.trim)(m.ver, v) => Cl::Take(v),
                _ => Cl::Commit,
            };
        }
        Cl::Take(v) => {
            s.steps += 1;
            s.w.queue.remove(0);
            s.cl = Cl::Look(v);
        }
        Cl::Commit => {
            s.steps += 1;
            s.w.park();
            if c.flip == Flip::Server {
                toggle(s);
                s.cl = Cl::Done;
            } else {
                s.cl = Cl::Flip;
            }
        }
        Cl::Flip => {
            s.steps += 1;
            toggle(s);
            s.cl = Cl::Done;
        }
        Cl::Done => {
            s.cur += 1;
            s.cl = Cl::Start;
            s.steps = 0;
        }
    }
}

fn step_reader(s: &mut State, c: Cfg) {
    match s.rd.clone() {
        Rd::Begin => {
            if s.attempts == 0 {
                s.start_ver = s.w.ver;
            }
            s.attempts += 1;
            s.last = None;
            s.bad_last = false;
            s.rd = Rd::Select { from: 0 };
        }
        Rd::Select { from } => match s.w.queue.iter().find(|m| m.serial >= from) {
            Some(m) => {
                s.rd = Rd::Dup {
                    serial: m.serial,
                    ver: m.ver,
                }
            }
            // (the end of the walk: a last message that could not be used is not the answer, the whole walk is made again, as the library's does; its older message may be stale)
            None => match s.last {
                Some(v) if !s.bad_last => {
                    s.result = Some(Ok(v));
                    s.rd = Rd::Done;
                }
                _ if s.attempts < WALKS => s.rd = Rd::Begin,
                _ => {
                    s.result = Some(Err("no usable message".into()));
                    s.rd = Rd::Done;
                }
            },
        },
        Rd::Dup { serial, ver } => {
            // (the message may have been taken since the select: its handle is gone)
            let there = s.w.queue.iter().any(|m| m.serial == serial);
            if !there && !c.skip_gone {
                s.result = Some(Err(format!(
                    "a gone handle of version {ver} ended the walk"
                )));
                s.rd = Rd::Done;
            } else {
                if there {
                    s.last = Some(ver);
                    if c.reader_front {
                        s.result = Some(Ok(ver));
                        s.rd = Rd::Done;
                        return;
                    }
                }
                s.rd = Rd::Select { from: serial + 1 };
            }
        }
        Rd::Done => {}
    }
}

fn step_watcher(s: &mut State) {
    if s.wt == 0 {
        s.bound_a = s.w.bit_a; // (the bit that is down: if A is up it binds B)
        s.bound_a = !s.bound_a;
        s.wt = 1;
    } else {
        s.seen = s.w.ver;
        s.wt = 2;
    }
}

fn check(s: &State) -> Result<(), String> {
    if !s
        .w
        .queue
        .windows(2)
        .all(|p| p[0].ver < p[1].ver && p[0].serial < p[1].serial)
    {
        return Err("the queue does not rise".into());
    }
    if s.w.queue.last().map(|m| m.ver) != Some(s.w.ver) {
        return Err(format!(
            "the newest state (version {}) is not last",
            s.w.ver
        ));
    }
    Ok(())
}

/// Explore every order of the actors' steps: the states reached, or the first violation.
fn explore(c: Cfg, leftover: bool, kills: [usize; 2]) -> Result<usize, String> {
    let init = State {
        w: World::new(leftover),
        cur: 0,
        cl: Cl::Start,
        steps: 0,
        kills,
        rd: Rd::Begin,
        start_ver: 0,
        last: None,
        bad_last: false,
        from: 0,
        attempts: 0,
        result: None,
        wt: 0,
        bound_a: false,
        seen: 0,
        woken: false,
    };
    let mut seen: HashSet<State> = HashSet::new();
    let mut stack = vec![init];
    while let Some(s) = stack.pop() {
        if !seen.insert(s.clone()) {
            continue;
        }
        check(&s)?;
        let mut any = false;
        if s.cur < 2 {
            let mut n = s.clone();
            step_claimant(&mut n, c);
            stack.push(n);
            any = true;
        }
        if s.rd != Rd::Done {
            let mut n = s.clone();
            step_reader(&mut n, c);
            stack.push(n);
            any = true;
        }
        if s.wt < 2 {
            let mut n = s.clone();
            step_watcher(&mut n);
            stack.push(n);
            any = true;
        }
        if !any {
            match &s.result {
                Some(Ok(v)) if *v >= s.start_ver => {}
                other => {
                    return Err(format!(
                        "the reader got {other:?} (it began at version {})",
                        s.start_ver
                    ))
                }
            }
            if s.w.ver > s.seen && !s.woken {
                return Err(format!(
                    "a watcher that looked at version {} was not woken by the commit to {}",
                    s.seen, s.w.ver
                ));
            }
        }
    }
    Ok(seen.len())
}

fn all(c: Cfg) -> Result<usize, String> {
    let mut total = 0;
    for leftover in [false, true] {
        for k0 in [0, 1, 2, 3, usize::MAX] {
            for k1 in [0, 1, 2, 3, usize::MAX] {
                total += explore(c, leftover, [k0, k1])
                    .map_err(|e| format!("leftover {leftover}, kills {k0}/{k1}: {e}"))?;
            }
        }
    }
    Ok(total)
}

#[test]
fn every_order_of_claimants_a_reader_and_a_watcher_keeps_the_newest_state_whole_and_heard() {
    let n = all(GOOD).unwrap_or_else(|e| panic!("{e}"));
    assert!(n > 5000, "the exploration reached {n} states");
}

#[test]
fn control_a_trim_that_takes_the_claims_own_version_loses_the_newest_state() {
    let bad = Cfg {
        trim: |front, claim| front <= claim,
        ..GOOD
    };
    let e = all(bad).unwrap_err();
    assert!(
        e.contains("is not last") || e.contains("the reader got"),
        "{e}"
    );
}

#[test]
fn control_a_reader_that_does_not_skip_a_gone_handle_fails() {
    let bad = Cfg {
        skip_gone: false,
        ..GOOD
    };
    let e = all(bad).unwrap_err();
    assert!(e.contains("gone handle"), "{e}");
}

#[test]
fn control_a_reader_of_the_front_message_reads_an_older_state() {
    let bad = Cfg {
        reader_front: true,
        ..GOOD
    };
    let e = all(bad).unwrap_err();
    assert!(e.contains("the reader got"), "{e}");
}

#[test]
fn control_a_flip_that_is_the_holders_step_leaves_a_watcher_asleep() {
    let bad = Cfg {
        flip: Flip::Holder,
        ..GOOD
    };
    let e = all(bad).unwrap_err();
    assert!(e.contains("not woken"), "{e}");
}

// ---------------------------------------------------------------------------------------------------------------- the copy's cursor
//
// Two threads of one process refresh the same copy of a description (`UnixObj::refresh`): each peeks the queue from the serial above the **copy's cursor** (a call that finds nothing
// is "unchanged"), and installs what it found (the copy's version, and with it the cursor). A commit has been made that the copy has not seen. The property: when a thread's refresh
// is over, **the copy shows the commit** (a thread that finds the queue unchanged and goes to sleep on the change bit must not be asleep on a state it has not looked at). The cursor
// that moves **after** the install keeps it; one that moves at the peek lets the second thread see "unchanged" while the first has installed nothing.

#[derive(Clone, PartialEq, Eq, Hash)]
struct Copy2 {
    ver: u64,
    cursor: u64,
    // per thread: 0 peek, 1 install (with what it found), 2 done
    pc: [u8; 2],
    found: [Option<(u64, u64)>; 2],
    ended_stale: bool,
}

fn explore_copy(cursor_early: bool) -> Result<usize, String> {
    // the queue: serial 1 is version 1 (what the copy has), serial 2 is version 2 (the commit)
    let queue = [(1u64, 1u64), (2, 2)];
    let init = Copy2 {
        ver: 1,
        cursor: 1,
        pc: [0, 0],
        found: [None, None],
        ended_stale: false,
    };
    let mut seen: HashSet<Copy2> = HashSet::new();
    let mut stack = vec![init];
    while let Some(s) = stack.pop() {
        if !seen.insert(s.clone()) {
            continue;
        }
        if s.ended_stale {
            return Err("a refresh ended with the copy older than the commit".into());
        }
        for t in 0..2 {
            let mut n = s.clone();
            match s.pc[t] {
                0 => {
                    n.found[t] = queue.iter().rev().find(|m| m.0 > s.cursor).copied();
                    if cursor_early {
                        if let Some(m) = n.found[t] {
                            n.cursor = n.cursor.max(m.0);
                        }
                    }
                    if n.found[t].is_some() {
                        n.pc[t] = 1;
                    } else {
                        n.pc[t] = 2;
                        // (unchanged: the thread is done; the copy must show the commit)
                        n.ended_stale = n.ver < 2;
                    }
                }
                1 => {
                    let (serial, ver) = n.found[t].unwrap_or((0, 0));
                    n.ver = n.ver.max(ver);
                    n.cursor = n.cursor.max(serial);
                    n.pc[t] = 2;
                }
                _ => continue,
            }
            stack.push(n);
        }
    }
    Ok(seen.len())
}

#[test]
fn a_cursor_that_moves_with_the_install_leaves_no_refresh_on_a_stale_copy() {
    assert!(explore_copy(false).unwrap() > 5);
}

#[test]
fn control_a_cursor_that_moves_at_the_peek_lets_a_second_thread_sleep_on_a_stale_copy() {
    let e = explore_copy(true).unwrap_err();
    assert!(e.contains("older than the commit"), "{e}");
}

// ---------------------------------------------------------------------------------------------------------------- the arming order of a waiter
//
// The protocol is the table on `UnixObj::change_binding` (libc/src/unix.rs). The world: a `cross` (X: stores `rec`, then asserts the description event's MOVED bit) and then `n`
// commits by the child that binds (`unixd` raises bit A at an odd commit and bit B at an even one, and lowers the other). A waiter takes four steps in some order (a receive that waits
// for a name: lower MOVED, read `rec`, bind, look), a commit or the cross may come between any two, and the waiter then sleeps. An EDGE binding reports once the bits of its mask that
// are set when it is made, and every assertion after. Wanted: every commit after the look ends the sleep (a commit before it was seen by the look). Each ordering mistake has a control.

#[derive(Clone, Copy, PartialEq, Debug)]
enum Step {
    /// Lower MOVED.
    Lower,
    /// Read `rec` (and, for a single-bit watcher, the bit that is down).
    ReadRec,
    /// Make the bindings (on MOVED, and on `R` if `rec` was read as set).
    Bind,
    /// Look at the state.
    Look,
}

#[derive(Clone, Copy, PartialEq)]
enum Watch {
    /// The wait for a name: R's down bit, bound at the step (once per wait).
    DownBit,
    /// A set: both bits, bound at the step, and a set is marked by a cross.
    BothBits,
    /// (a control) a set that binds the down bit, as the wait for a name does.
    SetDownBit,
}

fn bit_up(commits: u32, bit: u32) -> bool {
    // bit 0 is A (up after an odd number of commits), bit 1 is B (up after an even, non-zero number)
    if bit == 0 {
        !commits.is_multiple_of(2)
    } else {
        commits != 0 && commits.is_multiple_of(2)
    }
}

#[derive(Clone, Copy)]
enum Ev {
    A(Step),
    X,
    C,
}

/// Run one interleaving; `Err` when a commit after the look leaves the waiter asleep.
fn run(ev: &[Ev], watch: Watch) -> Result<(), String> {
    let (mut commits, mut rec, mut moved) = (0u32, false, false);
    let (mut seen_rec, mut chosen, mut bound, mut pending) = (false, 0u32, false, false);
    let mut looked: Option<u32> = None;
    let mut read_done = false;
    for &e in ev {
        match e {
            Ev::X => {
                rec = true;
                moved = true;
                // (a set that has read `rec` is marked by a cross; a wait for a name hears MOVED if it is bound)
                pending |= if watch == Watch::DownBit {
                    bound
                } else {
                    read_done
                };
            }
            Ev::C => {
                commits += 1;
                let raised = if commits % 2 == 1 { 0 } else { 1 };
                let mask_hit = match watch {
                    Watch::DownBit | Watch::SetDownBit => raised == chosen,
                    Watch::BothBits => true,
                };
                pending |= bound && seen_rec && mask_hit;
            }
            Ev::A(Step::Lower) => moved = false,
            Ev::A(Step::ReadRec) => {
                seen_rec = rec;
                read_done = true;
                chosen = if bit_up(commits, 0) { 1 } else { 0 };
            }
            Ev::A(Step::Bind) => {
                bound = true;
                if watch == Watch::DownBit {
                    pending |= moved;
                }
                if seen_rec {
                    pending |= match watch {
                        Watch::DownBit | Watch::SetDownBit => bit_up(commits, chosen),
                        Watch::BothBits => commits > 0,
                    };
                }
            }
            Ev::A(Step::Look) => looked = Some(commits),
        }
    }
    let looked = looked.unwrap();
    if commits > looked && !pending {
        return Err(format!(
            "{} commits, {} of them after the look, and the waiter sleeps: {:?}",
            commits,
            commits - looked,
            ev.iter()
                .map(|e| match e {
                    Ev::A(s) => format!("{s:?}"),
                    Ev::X => "cross".into(),
                    Ev::C => "commit".into(),
                })
                .collect::<Vec<_>>()
        ));
    }
    Ok(())
}

/// Every interleaving of the waiter's steps (in `order`) with the cross and `n` commits (n up to 4), for the cross first or not at all before the waiter's steps.
fn explore_order(order: &[Step], watch: Watch) -> Result<usize, String> {
    let mut runs = 0;
    for n in 1..=4usize {
        let env: Vec<Ev> = core::iter::once(Ev::X)
            .chain(core::iter::repeat_n(Ev::C, n))
            .collect();
        let total = order.len() + env.len();
        // (choose which of the `total` slots are the waiter's)
        for mask in 0u32..1 << total {
            if mask.count_ones() as usize != order.len() {
                continue;
            }
            let (mut ia, mut ie) = (0, 0);
            let mut ev = Vec::new();
            for i in 0..total {
                if mask >> i & 1 == 1 {
                    ev.push(Ev::A(order[ia]));
                    ia += 1;
                } else {
                    ev.push(env[ie]);
                    ie += 1;
                }
            }
            run(&ev, watch)?;
            runs += 1;
        }
    }
    Ok(runs)
}

use Step::{Bind, Look, Lower, ReadRec};

#[test]
fn a_wait_for_a_name_that_lowers_moved_reads_rec_binds_and_then_looks_is_woken_by_every_change() {
    assert!(explore_order(&[Lower, ReadRec, Bind, Look], Watch::DownBit).unwrap() > 200);
}

#[test]
fn control_rec_read_before_moved_is_lowered_loses_the_cross() {
    let e = explore_order(&[ReadRec, Lower, Bind, Look], Watch::DownBit).unwrap_err();
    assert!(e.contains("sleeps"), "{e}");
}

#[test]
fn control_a_look_before_the_bind_sleeps_through_the_commits_between() {
    let e = explore_order(&[Lower, ReadRec, Look, Bind], Watch::DownBit).unwrap_err();
    assert!(e.contains("sleeps"), "{e}");
}

#[test]
fn control_a_look_before_rec_is_read_sleeps_through_the_commits_between() {
    let e = explore_order(&[Lower, Look, ReadRec, Bind], Watch::DownBit).unwrap_err();
    assert!(e.contains("sleeps"), "{e}");
}

#[test]
fn a_set_that_binds_both_bits_edge_and_keeps_them_is_woken_by_every_commit_whenever_it_looked() {
    assert!(explore_order(&[ReadRec, Look, Bind], Watch::BothBits).unwrap() > 100);
}

#[test]
fn control_a_set_that_binds_the_down_bit_after_its_look_sleeps_through_an_even_number_of_commits() {
    let e = explore_order(&[ReadRec, Look, Bind], Watch::SetDownBit).unwrap_err();
    assert!(e.contains("sleeps"), "{e}");
}
