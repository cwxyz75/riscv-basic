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
            s.rd = Rd::Select { from: 0 };
        }
        Rd::Select { from } => match s.w.queue.iter().find(|m| m.serial >= from) {
            Some(m) => {
                s.rd = Rd::Dup {
                    serial: m.serial,
                    ver: m.ver,
                }
            }
            None => match s.last {
                Some(v) => {
                    s.result = Some(Ok(v));
                    s.rd = Rd::Done;
                }
                None if s.attempts < 3 => s.rd = Rd::Begin,
                None => {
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
    assert!(all(bad).is_err());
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
    assert!(all(bad).is_err());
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
