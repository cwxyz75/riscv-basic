//! The rules of `levels` against a reference that keeps what is really running, over every sequence of events to a bounded depth.
//!
//! The reference is a proper stack of activations: the waits and the handlers that are there. The rules have only their chain, which a
//! jump nothing saw leaves stale. After every event the two must agree on what the code that runs is and what lies under it.

use waitcore::levels::*;

const POINT: u32 = 16;
/// The program's own code.
const CLEAN: Marks = Marks {
    depth: 0,
    effect: 0,
    ran: 0,
    call: 0,
};

#[derive(Clone, Copy, Debug)]
enum WaitKind {
    /// A server call of a cancellation point, its place to be parked in taken.
    Server,
    /// A mutex's or a condition variable's.
    Library,
    /// `sigsuspend`'s, under a mask of its own.
    Masked,
}

#[derive(Clone, Copy, Debug)]
struct Act {
    /// The record the rules have of it.
    id: usize,
    wait: Option<WaitKind>,
    started: bool,
    /// Where its code runs.
    stack: Stack,
    sp: u64,
    /// A handler's context.
    ctx: (u64, u64),
}

#[derive(Clone)]
struct World {
    records: Vec<Level>,
    left: Vec<bool>,
    gone: Vec<bool>,
    now: State,
    /// What is really running, the oldest first.
    truth: Vec<Act>,
}

impl Chain for World {
    fn level(&self, id: usize) -> Level {
        self.records[id - 1]
    }
    fn leave(&mut self, id: usize) {
        self.left[id - 1] = true;
    }
    fn set_gone(&mut self, id: usize, gone: bool) {
        self.gone[id - 1] = gone;
    }
    fn gone(&self, id: usize) -> bool {
        self.gone[id - 1]
    }
}

#[derive(Clone, Copy, Debug)]
enum Event {
    Wait(WaitKind),
    WaitReturns,
    Signal {
        alternate: bool,
    },
    Starts,
    Returns,
    /// A changed `pc`, to code that never comes back: the program's code at this many activations.
    Gone(usize),
    /// A changed `pc`, to a call that comes back.
    Detour,
    /// Loads the context of the handler at this place.
    Loads(usize),
    Longjmp(usize),
}

const MAIN: (Stack, u64) = (Stack::Own, 1_000_000);

fn own_marks(kind: WaitKind) -> Marks {
    Marks {
        depth: 1,
        effect: 0,
        ran: 0,
        call: match kind {
            WaitKind::Server => POINT,
            _ => 0,
        },
    }
}

impl World {
    fn new() -> Self {
        World {
            records: Vec::new(),
            left: Vec::new(),
            gone: Vec::new(),
            now: State {
                top: NONE,
                marks: CLEAN,
            },
            truth: Vec::new(),
        }
    }

    /// The stack and `sp` of the code that runs when the first `n` activations are all there is.
    fn code_at(&self, n: usize) -> (Stack, u64) {
        if n == 0 {
            MAIN
        } else {
            let a = self.truth[n - 1];
            (a.stack, a.sp)
        }
    }

    /// Whether the code at `n` activations is the program's own.
    fn is_program(&self, n: usize) -> bool {
        n == 0 || {
            let a = self.truth[n - 1];
            a.wait.is_none() && a.started
        }
    }

    fn link(&mut self, kind: Kind, stack: Stack, at: u64) -> usize {
        self.records.push(Level {
            kind,
            under: self.now.top,
            stack,
            at,
        });
        self.left.push(false);
        self.gone.push(false);
        self.records.len()
    }

    fn events(&self) -> Vec<Event> {
        let mut e = Vec::new();
        let n = self.truth.len();
        let top = self.truth.last().copied();
        let in_wait = top.is_some_and(|a| a.wait.is_some());
        let in_stub = top.is_some_and(|a| a.wait.is_none() && !a.started);
        if self.is_program(n) {
            e.extend([
                Event::Wait(WaitKind::Server),
                Event::Wait(WaitKind::Library),
                Event::Wait(WaitKind::Masked),
            ]);
        }
        if top.is_some_and(|a| matches!(a.wait, Some(WaitKind::Masked))) {
            // (the call a wait under its own mask makes)
            e.push(Event::Wait(WaitKind::Server));
        }
        e.push(Event::Signal { alternate: false });
        e.push(Event::Signal { alternate: true });
        if in_wait {
            e.push(Event::WaitReturns);
        }
        if in_stub {
            e.push(Event::Starts);
        }
        if n > 0 && self.is_program(n) {
            e.push(Event::Returns);
            e.push(Event::Detour);
            for k in 0..n {
                if self.is_program(k) {
                    e.push(Event::Longjmp(k));
                    e.push(Event::Gone(k));
                }
            }
            for (j, a) in self.truth.iter().enumerate().take(n - 1) {
                if a.wait.is_none() && a.started {
                    e.push(Event::Loads(j));
                }
            }
        }
        e
    }

    /// The wait the context of the handler on top was taken in, past handlers that had not started: the lowest of that call's.
    fn taken_in_wait(&self) -> Option<usize> {
        let mut i = self.truth.len() - 1;
        while i > 0 && self.truth[i - 1].wait.is_none() && !self.truth[i - 1].started {
            i -= 1;
        }
        if i == 0 || self.truth[i - 1].wait.is_none() {
            return None;
        }
        while i > 0 && self.truth[i - 1].wait.is_some() {
            i -= 1;
        }
        Some(i)
    }

    /// Do `event`. `Err`: what the rules got wrong. `Ok(false)`: nothing follows (the process ends, as it must).
    fn step(&mut self, event: Event, fault: Fault) -> Result<bool, String> {
        let n = self.truth.len();
        let (stack, sp) = self.code_at(n);
        match event {
            Event::Wait(kind) => {
                prune(self, self.now.top, stack, sp, fault);
                let own = own_marks(kind);
                let id = self.link(
                    Kind::Wait {
                        holds_frames: matches!(kind, WaitKind::Server),
                        slot: matches!(kind, WaitKind::Server),
                        put_back: matches!(kind, WaitKind::Masked).then_some(100 + n as u64),
                        own,
                        before: self.now.marks,
                    },
                    stack,
                    sp - 2,
                );
                self.now = State {
                    top: id,
                    marks: own,
                };
                self.truth.push(Act {
                    id,
                    wait: Some(kind),
                    started: true,
                    stack,
                    sp: sp - 5,
                    ctx: (0, 0),
                });
            }
            Event::Signal { alternate } => {
                // (the stop looks at the stopped thread's `sp` first)
                prune(self, self.now.top, stack, sp, fault);
                let (to, at) = if alternate && stack != Stack::Alternate {
                    (Stack::Alternate, 500_000)
                } else {
                    (stack, sp - 10)
                };
                let pc = match self.truth.last() {
                    None => 4,
                    Some(a) if a.wait.is_some() => 1,
                    Some(a) if !a.started => 2,
                    Some(_) => 3,
                };
                let id = self.link(
                    Kind::Handler {
                        started: false,
                        taken: self.now.marks,
                        pc,
                        sp,
                    },
                    to,
                    at,
                );
                self.now = State {
                    top: id,
                    marks: CLEAN,
                };
                self.truth.push(Act {
                    id,
                    wait: None,
                    started: false,
                    stack: to,
                    sp: at - 5,
                    ctx: (pc, sp),
                });
            }
            Event::Starts => {
                let a = self.truth.last_mut().unwrap();
                a.started = true;
                let id = a.id;
                let Kind::Handler { started, .. } = &mut self.records[id - 1].kind else {
                    unreachable!()
                };
                *started = true;
            }
            Event::WaitReturns => {
                let a = self.truth.pop().unwrap();
                let l = self.level(a.id);
                let Kind::Wait { before, .. } = l.kind else {
                    unreachable!()
                };
                self.now = State {
                    top: l.under,
                    marks: before,
                };
            }
            Event::Returns => {
                let a = self.truth.pop().unwrap();
                self.now = handler_returns(self, a.id, a.ctx.0, a.ctx.1, fault);
            }
            Event::Detour => {
                let a = *self.truth.last().unwrap();
                let wait = self.taken_in_wait();
                let under = self.code_at(n - 1).1;
                // (the call runs at the interrupted `sp`, and returns to the interrupted `pc`)
                self.now = handler_returns(self, a.id, 99, under, fault);
                self.truth.pop();
                if let Some(i) = wait {
                    for w in &self.truth[i..] {
                        if w.wait.is_some() && !self.left[w.id - 1] {
                            return Err("a wait left is not told".into());
                        }
                    }
                    return Ok(false);
                }
            }
            Event::Gone(k) => {
                let a = *self.truth.last().unwrap();
                let wait = self.taken_in_wait();
                let k = wait.unwrap_or(k);
                let (_, dest) = self.code_at(k);
                self.now = handler_returns(self, a.id, 99, dest, fault);
                for w in &self.truth[k..] {
                    if wait.is_some() && w.wait.is_some() && !self.left[w.id - 1] {
                        return Err("a wait left is not told".into());
                    }
                }
                self.truth.truncate(k);
            }
            Event::Loads(j) => {
                let to = self.truth[j];
                let a = *self.truth.last().unwrap();
                self.now = handler_returns(self, a.id, to.ctx.0, to.ctx.1, fault);
                for w in &self.truth[j..] {
                    if w.wait.is_some() && !self.left[w.id - 1] {
                        return Err("a wait under a loaded context is not told".into());
                    }
                }
                self.truth.truncate(j);
            }
            Event::Longjmp(k) => {
                let to = if k == 0 { NONE } else { self.truth[k - 1].id };
                self.now = jump(self, self.now.top, to, CLEAN, fault);
                for w in &self.truth[k..] {
                    // (a wait the chain no longer holds was left by a jump nothing saw)
                    if w.wait.is_some() && !self.left[w.id - 1] {
                        return Err("a wait jumped past is not told".into());
                    }
                }
                self.truth.truncate(k);
            }
        }
        self.check(fault)?;
        // (the code of a wait that goes on looks whether it was left and says what the thread is)
        if let Some(a) = self.truth.last().copied() {
            if a.wait.is_some() {
                self.now = wait_runs(self, a.id);
                self.check(fault)?;
            }
        }
        Ok(true)
    }

    fn check(&self, fault: Fault) -> Result<(), String> {
        let n = self.truth.len();
        let (stack, sp) = self.code_at(n);
        let marks = match self.truth.last() {
            Some(a) if a.wait.is_some() => own_marks(a.wait.unwrap()),
            _ => CLEAN,
        };
        if self.now.marks != marks {
            return Err(format!("marks {:?}, not {marks:?}", self.now.marks));
        }
        // (what a stop of the thread would find)
        let top = self.now.top;
        let mut seen = self.clone();
        prune(&mut seen, top, stack, sp, fault);
        let holds = self
            .truth
            .iter()
            .any(|a| matches!(a.wait, Some(WaitKind::Server)));
        if holds_frames(&seen, top) != holds {
            return Err(format!("frames held: {}, not {holds}", !holds));
        }
        let taken = self
            .truth
            .iter()
            .filter(|a| matches!(a.wait, Some(WaitKind::Server)))
            .count();
        if slots(&seen, top) != taken {
            return Err(format!("slots {}, not {taken}", slots(&seen, top)));
        }
        let mut mask = None;
        let mut looking = false;
        for (i, a) in self.truth.iter().enumerate().rev() {
            match a.wait {
                Some(WaitKind::Masked) => {
                    mask = Some(100 + i as u64);
                    break;
                }
                Some(_) => looking = true,
                None if a.started || looking => break,
                None => {}
            }
        }
        if put_back(&seen, top, fault) != mask {
            return Err(format!(
                "mask put back {:?}, not {mask:?}",
                put_back(&seen, top, fault)
            ));
        }
        for a in &self.truth {
            if a.wait.is_some() && self.left[a.id - 1] {
                return Err("a wait that is there is said to be left".into());
            }
        }
        Ok(())
    }
}

fn search(
    world: &World,
    fault: Fault,
    depth: u32,
    path: &mut Vec<Event>,
    seen: &mut u64,
) -> Result<(), String> {
    if depth == 0 {
        return Ok(());
    }
    for event in world.events() {
        let mut next = world.clone();
        path.push(event);
        *seen += 1;
        match next.step(event, fault) {
            Err(e) => return Err(format!("{e}: {path:?}")),
            Ok(true) => search(&next, fault, depth - 1, path, seen)?,
            Ok(false) => {}
        }
        path.pop();
    }
    Ok(())
}

/// Shortest first: the depth at which something is wrong, and what.
fn run(fault: Fault, depth: u32) -> Result<u64, String> {
    let mut seen = 0;
    for d in 1..=depth {
        seen = 0;
        search(&World::new(), fault, d, &mut Vec::new(), &mut seen)?;
    }
    Ok(seen)
}

const DEPTH: u32 = 9;

#[test]
fn the_rules_agree_with_what_runs() {
    let seen = run(Fault::None, DEPTH).unwrap_or_else(|e| panic!("{e}"));
    println!("{seen} events at depth {DEPTH}");
}

#[test]
fn each_planted_fault_is_caught() {
    for fault in [
        Fault::KeepsTheWait,
        Fault::DoesNotTell,
        Fault::SeesUnstarted,
        Fault::LooksThroughOne,
        Fault::NoSwitch,
        Fault::PcOnly,
        Fault::NoPrune,
        Fault::KeepsAlternate,
        Fault::KeepsOwnMarks,
        Fault::LeavesOneWait,
        Fault::JumpDoesNotTell,
    ] {
        match run(fault, DEPTH) {
            Ok(_) => panic!("{fault:?}: not caught"),
            Err(e) => println!("{fault:?}: {e}"),
        }
    }
}

/// Long runs, further than every sequence can be tried.
#[test]
fn long_random_runs_agree() {
    let mut seed = 0x9e37_79b9_7f4a_7c15u64;
    let mut next = move || {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        seed
    };
    let mut shortest: Option<(String, Vec<Event>)> = None;
    for _ in 0..400_000 {
        let mut world = World::new();
        let mut path = Vec::new();
        let limit = shortest.as_ref().map_or(60, |(_, p)| p.len() - 1);
        for _ in 0..limit {
            let events = world.events();
            let event = events[next() as usize % events.len()];
            path.push(event);
            match world.step(event, Fault::None) {
                Err(e) => {
                    shortest = Some((e, path.clone()));
                    break;
                }
                Ok(true) => {}
                Ok(false) => break,
            }
        }
    }
    if let Some((e, path)) = shortest {
        panic!("{e}: {path:?}");
    }
}
