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
// The protocol is the table on `UnixObj::change_binding` (libc/src/unix.rs). Rule 0: no waiter ever lowers anything; every wait binds first, reads second and looks third, on the
// kernel's EDGE semantics (a write of 1 is an assertion whether or not the bit was up; a bind reports the bits that are up once; every later assertion is a packet).
//
// The world: the description's `rec` in the waiter's process (0, or the id of an `R`), its MOVED bit, and the change bits of the *current* `R`. **One `R` per cross**: a cross makes a
// new `R` (both bits down, no commits), a detach makes the crossing process's `rec` 0 (another process's `rec` stays: `proc2`). Environment events, in any order: RINGS (cross, detach,
// cross, ...: each asserts MOVED), COMMITS by a holder of the current `R` (commit k raises bit A when k is odd, B when even), and, in the server-death scenarios, PARK (a commit's
// message is parked but its flip never comes) and GONE (the server's end of `R` is closed: PEER_CLOSED on `R`). A waiter takes its steps in some order with the environment's events
// between any two, and then sleeps. Wanted: **any environment event after the waiter's look ends its sleep** (what was before the look was seen by it). A second waiter in the old protocol
// lowers MOVED at any time (`Ev::Other`); in the protocol that is built nobody lowers, so a second waiter's binds and looks change nothing that the first depends on (they are
// bindings on its own port), which is why `Other` does nothing there. A **kept** slot (a later pass of one call whose binding on `R` is kept while the wanted `R` is the same) is
// not bound again, so it gets no report at the bind.

#[derive(Clone, Copy, PartialEq, Debug)]
enum Step {
    /// The old protocol: lower MOVED.
    Lower,
    /// Bind MOVED edge on the waiter's port.
    BindMoved,
    /// Read `rec` (and the change bit that is down).
    ReadRec,
    /// Bind `R`'s change bits that were read (if `rec` was read as set).
    BindR,
    /// The old protocol: bind MOVED and R together.
    BindOld,
    /// Look at the state.
    Look,
}

#[derive(Clone, Copy, Default)]
struct Arm {
    /// Bind both change bits (else the one that was down at the read).
    both: bool,
    /// PEER_CLOSED is in the binding on `R`.
    pc: bool,
    /// The old protocol: a second waiter lowers MOVED.
    lowering: bool,
    /// A set: a ring marks a set that has read `rec`.
    set: bool,
    /// The waiter is in a process that did not detach: a detach does not clear its `rec`.
    proc2: bool,
    /// A later pass of one call: MOVED is bound already (and, once there is a first `R`, so is a binding on it).
    later: bool,
    /// The slot on `R` is kept (not bound again) when the wanted `R` is the one bound.
    kept: bool,
    /// (a control) the slot is kept whatever `R` it is on.
    stale_keep: bool,
    /// The look fails (the handle table is full): the pass either returns the error (the call fails) or, when `swallow`, takes it for "nothing new" and sleeps.
    fail_look: bool,
    swallow: bool,
}

fn bit_up(commits: u32, bit: u32) -> bool {
    // bit 0 is A (up after an odd number of commits), bit 1 is B (up after an even, non-zero number)
    if bit == 0 {
        !commits.is_multiple_of(2)
    } else {
        commits != 0 && commits.is_multiple_of(2)
    }
}

#[derive(Clone, Copy, Debug)]
enum Ev {
    A(Step),
    /// A ring: a cross (a new `R`) or a detach.
    Ring,
    Commit,
    /// A message is parked and the flip never comes.
    Park,
    /// The server's end of `R` is closed.
    Gone,
    /// A second waiter's lowering of MOVED (only the old protocol has one).
    Other,
}

/// Run one interleaving; `Err` when something after the look leaves the waiter asleep.
fn run(ev: &[Ev], c: Arm) -> Result<(), String> {
    let (mut commits, mut rings, mut world_r, mut gone, mut moved_up) =
        (0u32, 0u32, 0u32, false, false);
    let (mut w_rec, mut read_rid, mut chosen, mut read_done) = (0u32, 0u32, 0u32, false);
    let (mut bound_moved, mut bound_rid, mut pending) = (c.later, None::<u32>, false);
    let (mut rec_at_look, mut looked, mut need) = (0u32, false, false);
    let mut started = false;
    for &e in ev {
        // (a later pass of the same call: the first pass's report of what was up at its bind is taken; this pass starts clean, with MOVED (and `R`, if there was one) bound already)
        if c.later && !started && matches!(e, Ev::A(_)) {
            started = true;
            pending = false;
            if c.kept && rings >= 1 {
                bound_rid = Some(1);
            }
        }
        match e {
            Ev::Ring => {
                need |= looked;
                rings += 1;
                if rings % 2 == 1 {
                    world_r = rings;
                    commits = 0;
                    gone = false;
                    w_rec = rings;
                } else if !c.proc2 {
                    w_rec = 0;
                }
                moved_up = true;
                pending |= bound_moved;
                // (a set that has read `rec` is marked by a ring)
                pending |= c.set && read_done;
            }
            Ev::Commit => {
                need |= looked && rec_at_look != 0;
                commits += 1;
                let raised = if commits % 2 == 1 { 0 } else { 1 };
                pending |= bound_rid == Some(world_r) && (c.both || raised == chosen);
            }
            Ev::Park => need |= looked && rec_at_look != 0,
            Ev::Gone => {
                gone = true;
                pending |= bound_rid == Some(world_r) && c.pc;
            }
            Ev::Other => {
                if c.lowering {
                    moved_up = false;
                }
            }
            Ev::A(Step::Lower) => moved_up = false,
            Ev::A(Step::BindMoved) => {
                bound_moved = true;
                pending |= moved_up;
            }
            Ev::A(Step::ReadRec) => {
                read_rid = w_rec;
                read_done = true;
                chosen = if bit_up(commits, 0) { 1 } else { 0 };
            }
            Ev::A(Step::BindR) | Ev::A(Step::BindOld) => {
                if matches!(e, Ev::A(Step::BindOld)) {
                    bound_moved = true;
                    pending |= moved_up;
                }
                let same = if c.stale_keep {
                    bound_rid.is_some()
                } else {
                    bound_rid == Some(read_rid)
                };
                if read_rid != 0 && !(c.kept && same) {
                    bound_rid = Some(read_rid);
                    if read_rid == world_r {
                        let up = if c.both {
                            commits > 0
                        } else {
                            bit_up(commits, chosen)
                        };
                        pending |= up || (gone && c.pc);
                    }
                }
            }
            Ev::A(Step::Look) => {
                looked = true;
                rec_at_look = w_rec;
                if c.fail_look {
                    if !c.swallow {
                        // (the call fails with the error: nothing sleeps)
                        return Ok(());
                    }
                    // (the error is taken for "nothing new": the packet that woke the pass is gone, and the state is the one before)
                    pending = false;
                    need = true;
                }
            }
        }
    }
    if need && !pending {
        return Err(format!(
            "something after the look (a ring, a commit or a park of a record the look followed, or a look that failed) and the waiter sleeps: {ev:?}"
        ));
    }
    Ok(())
}

/// The environments: a first ring, then up to two more rings and up to four commits in any order; or, for the server-death scenarios, a few fixed ones that end with a park and a gone.
fn envs(pc: bool) -> Vec<Vec<Ev>> {
    if pc {
        use Ev::{Commit, Gone, Park, Ring};
        return vec![
            vec![Ring, Park, Gone],
            vec![Ring, Commit, Park, Gone],
            vec![Ring, Commit, Commit, Park, Gone],
            vec![Ring, Ring, Ring, Park, Gone],
            vec![Ring, Ring, Ring, Commit, Park, Gone],
        ];
    }
    let mut out: Vec<Vec<Ev>> = Vec::new();
    fn grow(cur: &mut Vec<Ev>, rings: u32, commits: u32, out: &mut Vec<Vec<Ev>>) {
        out.push(cur.clone());
        if rings < 3 {
            cur.push(Ev::Ring);
            grow(cur, rings + 1, commits, out);
            cur.pop();
        }
        if commits < 4 {
            cur.push(Ev::Commit);
            grow(cur, rings, commits + 1, out);
            cur.pop();
        }
    }
    grow(&mut vec![Ev::Ring], 1, 0, &mut out);
    out
}

fn walk(
    a: &[Step],
    e: &[Ev],
    o: usize,
    cur: &mut Vec<Ev>,
    c: Arm,
    runs: &mut usize,
) -> Result<(), String> {
    if a.is_empty() && e.is_empty() && o == 0 {
        *runs += 1;
        return run(cur, c);
    }
    if let Some((&s, rest)) = a.split_first() {
        cur.push(Ev::A(s));
        let r = walk(rest, e, o, cur, c, runs);
        cur.pop();
        r?;
    }
    if let Some((&x, rest)) = e.split_first() {
        cur.push(x);
        let r = walk(a, rest, o, cur, c, runs);
        cur.pop();
        r?;
    }
    if o > 0 {
        cur.push(Ev::Other);
        let r = walk(a, e, o - 1, cur, c, runs);
        cur.pop();
        r?;
    }
    Ok(())
}

/// Every interleaving of the waiter's steps (in `order`) with the environments and, when the protocol has one, a second waiter's lowering at any place.
fn explore_order(order: &[Step], c: Arm, pc_env: bool) -> Result<usize, String> {
    let mut runs = 0;
    let others: &[usize] = if c.lowering { &[0, 1] } else { &[0] };
    for env in &envs(pc_env) {
        for &o in others {
            walk(order, env, o, &mut Vec::new(), c, &mut runs)?;
        }
    }
    Ok(runs)
}

use Step::{BindMoved, BindOld, BindR, Look, Lower, ReadRec};

/// The wait for a name as built: both bits and PEER_CLOSED, EDGE, in a kept slot.
const NAME: Arm = Arm {
    both: true,
    pc: true,
    lowering: false,
    set: false,
    proc2: false,
    later: false,
    kept: false,
    stale_keep: false,
    fail_look: false,
    swallow: false,
};

#[test]
fn a_wait_for_a_name_that_binds_moved_once_and_then_reads_rec_binds_r_and_looks_is_woken_by_every_change(
) {
    // (the first pass: MOVED is bound at its start, in front of everything; every later pass of the call: bound already, the pass reads, binds R's bits (kept while it is the same R) and looks)
    assert!(explore_order(&[BindMoved, ReadRec, BindR, Look], NAME, false).unwrap() > 5_000);
    for proc2 in [false, true] {
        for kept in [false, true] {
            let c = Arm {
                later: true,
                kept,
                proc2,
                ..NAME
            };
            assert!(explore_order(&[ReadRec, BindR, Look], c, false).unwrap() > 1_000);
        }
    }
}

#[test]
fn the_wait_for_a_name_hears_the_server_of_r_go_after_a_parked_commit_that_was_never_flipped() {
    // (a later pass of a call that began before the cross: MOVED is bound, the record is known, its server dies after a park whose flip never comes)
    for kept in [false, true] {
        let c = Arm {
            later: true,
            kept,
            ..NAME
        };
        assert!(explore_order(&[ReadRec, BindR, Look], c, true).unwrap() > 50);
    }
}

#[test]
fn control_a_binding_without_peer_closed_sleeps_through_the_death_of_the_server() {
    let c = Arm {
        later: true,
        pc: false,
        ..NAME
    };
    let e = explore_order(&[ReadRec, BindR, Look], c, true).unwrap_err();
    assert!(e.contains("sleeps"), "{e}");
}

#[test]
fn control_a_slot_that_is_kept_whatever_record_it_is_on_sleeps_through_the_commits_of_a_new_one() {
    // (a re-cross makes a new `R`, whose bits the kept binding of the old one does not carry)
    let c = Arm {
        later: true,
        kept: true,
        stale_keep: true,
        ..NAME
    };
    let e = explore_order(&[ReadRec, BindR, Look], c, false).unwrap_err();
    assert!(e.contains("sleeps"), "{e}");
}

#[test]
fn control_the_lowering_protocol_loses_a_cross_to_a_second_waiter_that_lowers() {
    // (lower, read rec, bind, look: another waiter's lowering between this one's lower and its bind erases the ring)
    let c = Arm {
        lowering: true,
        ..NAME
    };
    let e = explore_order(&[Lower, ReadRec, BindOld, Look], c, false).unwrap_err();
    assert!(e.contains("sleeps"), "{e}");
    // (and it was the second waiter that did it: alone, the order is sound)
    assert!(explore_order(&[Lower, ReadRec, BindOld, Look], NAME, false).unwrap() > 1_000);
}

#[test]
fn control_one_bit_bound_after_the_look_sleeps_through_the_events_between() {
    // (with both bits an order of look and bind does not matter, as a set's shows; with the one that was down it does)
    let c = Arm {
        later: true,
        both: false,
        ..NAME
    };
    let e = explore_order(&[ReadRec, Look, BindR], c, false).unwrap_err();
    assert!(e.contains("sleeps"), "{e}");
}

#[test]
fn control_a_look_before_the_one_bit_is_read_sleeps_through_the_events_between() {
    let c = Arm {
        later: true,
        both: false,
        ..NAME
    };
    let e = explore_order(&[Look, ReadRec, BindR], c, false).unwrap_err();
    assert!(e.contains("sleeps"), "{e}");
}

#[test]
fn control_a_wait_that_never_binds_moved_sleeps_through_a_cross_after_its_read() {
    // (the read of `rec` as 0, a cross, the look: nothing bound for the ring)
    let e = explore_order(&[ReadRec, BindR, Look], NAME, false).unwrap_err();
    assert!(e.contains("sleeps"), "{e}");
}

#[test]
fn a_look_that_fails_fails_the_call_and_one_taken_for_nothing_new_sleeps_forever() {
    // (the pass was woken by a packet, which is taken; the look that follows fails because the handle table is full)
    let c = Arm {
        later: true,
        fail_look: true,
        ..NAME
    };
    assert!(explore_order(&[ReadRec, BindR, Look], c, false).unwrap() > 1_000);
}

#[test]
fn control_a_failed_look_that_is_taken_for_nothing_new_sleeps_forever() {
    let c = Arm {
        later: true,
        fail_look: true,
        swallow: true,
        ..NAME
    };
    let e = explore_order(&[ReadRec, BindR, Look], c, false).unwrap_err();
    assert!(e.contains("sleeps"), "{e}");
}

#[test]
fn a_set_that_binds_both_bits_edge_and_keeps_them_is_woken_by_every_change_whenever_it_looked() {
    let c = Arm { set: true, ..NAME };
    assert!(explore_order(&[ReadRec, Look, BindR], c, false).unwrap() > 2_000);
    assert!(explore_order(&[ReadRec, Look, BindR], c, true).unwrap() > 20);
}

#[test]
fn control_a_set_that_binds_the_down_bit_after_its_look_sleeps_through_an_even_number_of_commits() {
    let c = Arm {
        set: true,
        both: false,
        ..NAME
    };
    let e = explore_order(&[ReadRec, Look, BindR], c, false).unwrap_err();
    assert!(e.contains("sleeps"), "{e}");
}

#[test]
fn control_a_set_without_peer_closed_sleeps_through_the_death_of_the_server() {
    let c = Arm {
        set: true,
        pc: false,
        ..NAME
    };
    let e = explore_order(&[ReadRec, Look, BindR], c, true).unwrap_err();
    assert!(e.contains("sleeps"), "{e}");
}

// ---------------------------------------------------------------------------------------------------------------- an install is tied to the record it was fetched from
//
// A thread loads `rec` (R1), fetches R1's newest message `(version 5, serial 7)` and installs it; meanwhile the description is detached and crossed again, which makes a new record
// `R2` and resets the copy's version and cursor (`rec_ver = 1`, `rec_serial = 0`). An install that does not look at `rec` again, under the lock the new record's stores are made
// under, puts R1's version and cursor on R2: R2's commits at lower serials are then never looked at.

fn install_after_a_recross(guarded: bool) -> Result<usize, String> {
    #[derive(Clone, Copy)]
    enum X {
        Load,
        Fetch,
        Install,
    }
    #[derive(Clone, Copy)]
    enum Y {
        Detach,
        Cross,
    }
    let xs = [X::Load, X::Fetch, X::Install];
    let ys = [Y::Detach, Y::Cross];
    let mut runs = 0;
    for mask in 0u32..1 << 5 {
        if mask.count_ones() != 3 {
            continue;
        }
        let (mut ix, mut iy) = (0, 0);
        // (the copy: rec, version, cursor; the thread's: what it loaded, what it fetched)
        let (mut rec, mut ver, mut serial) = (1u32, 3u64, 4u64);
        let (mut loaded, mut fetched) = (0u32, (0u64, 0u64));
        for i in 0..5 {
            if mask >> i & 1 == 1 {
                match xs[ix] {
                    X::Load => loaded = rec,
                    // (R1's newest message is version 5, serial 7; R2's is version 1, serial 1)
                    X::Fetch => fetched = if loaded == 1 { (5, 7) } else { (1, 1) },
                    X::Install => {
                        if !guarded || rec == loaded {
                            (ver, serial) = fetched;
                        }
                    }
                }
                ix += 1;
            } else {
                match ys[iy] {
                    Y::Detach => rec = 0,
                    Y::Cross => {
                        rec = 2;
                        ver = 1;
                        serial = 0;
                    }
                }
                iy += 1;
            }
        }
        runs += 1;
        // (the copy of R2 must not carry R1's version and cursor; an install before the detach is R1's own and was lost with it)
        if rec == 2 && (ver, serial) == (5, 7) {
            return Err(format!(
                "R2's copy has version {ver} and cursor {serial} from R1 (mask {mask:05b})"
            ));
        }
    }
    Ok(runs)
}

#[test]
fn an_install_that_looks_at_rec_again_under_the_lock_leaves_a_new_record_its_own_version_and_cursor(
) {
    assert!(install_after_a_recross(true).unwrap() > 5);
}

#[test]
fn control_an_install_of_a_stale_record_puts_its_version_and_cursor_on_the_new_one() {
    let e = install_after_a_recross(false).unwrap_err();
    assert!(e.contains("from R1"), "{e}");
}
