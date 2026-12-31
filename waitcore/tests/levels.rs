//! The rules of `levels` against a reference that keeps what is really running, over every sequence of events to a bounded depth and
//! over long random ones.
//!
//! The reference is a proper stack of activations: the library functions, the waits and the handlers that are there. The rules have
//! their table, which a jump nothing saw leaves stale. After every event the two must agree on where the code that runs is, what its
//! call has been through, and what a stop of the thread would find under it.

use waitcore::levels::*;

#[derive(Clone, Copy, Debug, PartialEq)]
enum WaitKind {
    /// A server call of a cancellation point, its place to be parked in taken.
    Server,
    /// A mutex's or a condition variable's.
    Library,
    /// `sigsuspend`'s, under a mask of its own.
    Masked,
}

#[derive(Clone, Copy, Debug)]
enum What {
    /// In a library function, not waiting.
    Entry,
    Wait(WaitKind, Wait),
    Handler(Handler),
    /// The program's code that a handler's changed `pc` went to, at the `sp` the context had.
    Detoured,
}

#[derive(Clone, Copy, Debug)]
struct Act {
    what: What,
    /// The history of the call, if this is library code (a call's history is kept by its first activation).
    history: History,
    /// Where its code runs.
    stack: Stack,
    sp: u64,
}

#[derive(Clone)]
struct World {
    table: Vec<Level>,
    /// The calls said to be left, by the serial of their outermost wait.
    left: Vec<u64>,
    now: Marks,
    /// What is really running, the oldest first.
    truth: Vec<Act>,
    serial: u64,
}

impl Table for World {
    fn len(&self) -> usize {
        self.table.len()
    }
    fn get(&self, i: usize) -> Level {
        match self.table[i] {
            // (`started` is the master's; a handler no longer there has run)
            Level::Handler(h) => {
                let master = self.truth.iter().find_map(|a| match a.what {
                    What::Handler(m) if m.serial == h.serial => Some(m.started),
                    _ => None,
                });
                Level::Handler(Handler {
                    started: master.unwrap_or(true),
                    ..h
                })
            }
            l => l,
        }
    }
    fn set(&mut self, i: usize, level: Level) {
        self.table[i] = level;
    }
    fn truncate(&mut self, n: usize) {
        self.table.truncate(n);
    }
    fn push(&mut self, level: Level) {
        self.table.push(level);
    }
    fn leave(&mut self, call: u64) {
        self.left.push(call);
    }
}

#[derive(Clone, Copy, Debug)]
enum Event {
    /// Into a library function.
    Enter,
    Exit,
    Wait(WaitKind),
    WaitReturns,
    /// Library code does something of its call.
    Progress,
    /// The program's code calls further down its stack.
    Deeper,
    /// The program's code goes on on a stack of its own making.
    Elsewhere,
    Signal {
        alternate: bool,
    },
    Starts,
    Returns,
    /// A changed `pc`, to code that never comes back: the program's code at this many activations.
    Gone(usize),
    /// A changed `pc` at the same `sp`, far off: the way out to a recovery point.
    Detour,
    /// A changed `pc` at the same `sp`, one instruction on.
    Step,
    /// Loads the context of the handler at this place.
    Loads(usize),
    Longjmp(usize),
}

const OWN: Stack = Stack(1);
/// Above the thread's own stack, so that a rule that looks at addresses alone takes the own stack's levels for gone.
const OTHER: Stack = Stack(2);
const MAIN: (Stack, u64) = (OWN, 1_000_000);
const ALTERNATE_TOP: u64 = 500_000;
const OTHER_TOP: u64 = 2_000_000;

impl World {
    fn new() -> Self {
        World {
            table: Vec::new(),
            left: Vec::new(),
            now: Marks::default(),
            truth: Vec::new(),
            serial: 0,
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
        n == 0
            || matches!(self.truth[n - 1].what, What::Handler(h) if h.started)
            || matches!(self.truth[n - 1].what, What::Detoured)
    }

    fn place(&self) -> Place {
        match self.truth.last().map(|a| a.what) {
            Some(What::Entry) => Place {
                depth: 1,
                point: false,
                wait: 0,
            },
            Some(What::Wait(_, w)) => w.own,
            _ => Place::default(),
        }
    }

    /// Whether activations `a` and `a - 1` are one public call's.
    fn same_call(&self, a: usize) -> bool {
        a > 0
            && matches!(
                (self.truth[a - 1].what, self.truth[a].what),
                (What::Entry, What::Wait(..))
                    | (
                        What::Wait(WaitKind::Masked, _),
                        What::Wait(WaitKind::Server, _)
                    )
            )
    }

    /// The first activation of the call that activation `i` is of.
    fn call_start(&self, mut i: usize) -> usize {
        while self.same_call(i) {
            i -= 1;
        }
        i
    }

    /// The outermost wait's serial of the call that activation `i`, a wait, is of.
    fn call_of(&self, i: usize) -> u64 {
        let What::Wait(_, w) = self.truth[i].what else {
            unreachable!("a wait");
        };
        w.call
    }

    fn events(&self) -> Vec<Event> {
        let mut e = Vec::new();
        let n = self.truth.len();
        let top = self.truth.last().map(|a| a.what);
        if self.is_program(n) {
            e.extend([
                Event::Enter,
                Event::Wait(WaitKind::Server),
                Event::Wait(WaitKind::Library),
                Event::Wait(WaitKind::Masked),
                Event::Deeper,
            ]);
            if n > 0 && self.code_at(n).0 == OWN {
                e.push(Event::Elsewhere);
            }
        }
        match top {
            Some(What::Entry) => e.extend([
                Event::Exit,
                Event::Progress,
                Event::Wait(WaitKind::Server),
                Event::Wait(WaitKind::Masked),
            ]),
            Some(What::Wait(kind, _)) => {
                e.extend([Event::WaitReturns, Event::Progress]);
                if kind == WaitKind::Masked {
                    // (the call a wait under its own mask makes)
                    e.push(Event::Wait(WaitKind::Server));
                }
            }
            Some(What::Handler(h)) if !h.started => e.push(Event::Starts),
            _ => {}
        }
        e.push(Event::Signal { alternate: false });
        e.push(Event::Signal { alternate: true });
        if matches!(top, Some(What::Detoured)) {
            e.extend((0..n).filter(|&k| self.may_abandon(k)).map(Event::Longjmp));
        }
        if n > 0 && self.is_program(n) && matches!(top, Some(What::Handler(_))) {
            e.push(Event::Returns);
            e.push(Event::Detour);
            e.push(Event::Step);
            for k in 0..n {
                if self.may_abandon(k) {
                    e.push(Event::Longjmp(k));
                    e.push(Event::Gone(k));
                }
            }
            for (j, a) in self.truth.iter().enumerate().take(n - 1) {
                if matches!(a.what, What::Handler(h) if h.started) {
                    e.push(Event::Loads(j));
                }
            }
        }
        e
    }

    /// Whether the program may leave for the code at `k` activations for good: what stays behind on a stack of the program's own
    /// making may be resumed, so only levels on the destination's stack or the alternate one may be abandoned.
    fn may_abandon(&self, k: usize) -> bool {
        if !self.is_program(k) {
            return false;
        }
        let (to, _) = self.code_at(k);
        self.truth[k..].iter().all(|a| {
            let at = match a.what {
                What::Wait(_, w) => w.stack,
                What::Handler(h) => h.stack,
                _ => return true,
            };
            at == to || at == Stack::ALTERNATE || at == OWN && to == OWN
        })
    }

    /// The call whose wait the context of the handler on top was taken in, past handlers that had not started.
    fn taken_in(&self) -> u64 {
        let top = self.truth.len() - 1;
        let call_at = |i: usize| {
            if i > 0 && matches!(self.truth[i - 1].what, What::Wait(..)) {
                self.call_of(i - 1)
            } else {
                0
            }
        };
        let mut i = top;
        while i > 0 && matches!(self.truth[i - 1].what, What::Handler(h) if !h.started) {
            i -= 1;
        }
        match call_at(i) {
            0 => call_at(top),
            call => call,
        }
    }

    /// The history of the call whose code runs at `n` activations gets `ran`.
    fn ran(&mut self, n: usize, ran: u32) {
        if n > 0 && matches!(self.truth[n - 1].what, What::Entry | What::Wait(..)) {
            let i = self.call_start(n - 1);
            self.truth[i].history.ran |= ran;
        }
    }

    /// The activations from `n` up are gone: the calls with a wait among them must have been told (those of a jump on a stack that
    /// is not the thread's need not be).
    fn drop_told(&mut self, n: usize, jumped: bool) -> Result<(), String> {
        for a in self.truth.iter().skip(n) {
            if let What::Wait(_, w) = a.what {
                if !self.left.contains(&w.call) && !(jumped && w.stack == OTHER) {
                    return Err(format!("the call {} is left and not told", w.call));
                }
            }
        }
        self.truth.truncate(n);
        Ok(())
    }

    fn master(&self) -> Option<Wait> {
        self.truth.iter().rev().find_map(|a| match a.what {
            What::Wait(_, w) if w.serial == self.now.place.wait => Some(w),
            _ => None,
        })
    }

    /// Do `event`. `Err`: what the rules got wrong. `Ok(false)`: nothing follows (the process ends, as it must).
    fn step(&mut self, event: Event, fault: Fault) -> Result<bool, String> {
        let n = self.truth.len();
        let (stack, sp) = self.code_at(n);
        match event {
            Event::Enter => {
                self.now.place.depth = 1;
                self.now.history = History::default();
                self.truth.push(Act {
                    what: What::Entry,
                    history: History::default(),
                    stack,
                    sp: sp - 5,
                });
            }
            Event::Exit => {
                self.truth.pop();
                self.now = Marks::default();
            }
            Event::Wait(kind) => {
                self.serial += 1;
                let serial = self.serial;
                let outer = match self.truth.last().map(|a| a.what) {
                    Some(What::Wait(_, o)) => Some(o),
                    _ => None,
                };
                if outer.is_none() && self.is_program(n) {
                    self.now.history = History::default();
                }
                let own = Place {
                    depth: 1,
                    point: kind == WaitKind::Server,
                    wait: serial,
                };
                let w = Wait {
                    serial,
                    call: outer.map_or(serial, |o| o.call),
                    holds_frames: kind == WaitKind::Server,
                    slot: kind == WaitKind::Server,
                    put_back: outer
                        .and_then(|o| o.put_back)
                        .or((kind == WaitKind::Masked).then_some(1 << (serial % 60))),
                    own,
                    stack,
                    at: sp - 2,
                };
                self.now.place = own;
                self.truth.push(Act {
                    what: What::Wait(kind, w),
                    history: History::default(),
                    stack,
                    sp: sp - 5,
                });
            }
            Event::WaitReturns => {
                self.truth.pop();
                // (the caller's own code says where it is)
                self.now.place = self.place();
                if self.is_program(self.truth.len()) {
                    self.now = Marks::default();
                }
            }
            Event::Progress => {
                self.now.history.effect += 1;
                let i = self.call_start(n - 1);
                self.truth[i].history.effect += 1;
            }
            Event::Deeper => {
                if n == 0 {
                    return Ok(false);
                }
                self.truth[n - 1].sp -= 3;
            }
            Event::Elsewhere => {
                // (deeper than anything already there)
                self.truth[n - 1].stack = OTHER;
                self.truth[n - 1].sp = OTHER_TOP - 100 * n as u64;
            }
            Event::Signal { alternate } => {
                let (to, at) = if alternate && stack != Stack::ALTERNATE {
                    (Stack::ALTERNATE, ALTERNATE_TOP)
                } else {
                    (stack, sp - 10)
                };
                let pc = match self.truth.last().map(|a| a.what) {
                    None => 4,
                    Some(What::Wait(..)) => 1,
                    Some(What::Entry) => 5,
                    Some(What::Handler(h)) if !h.started => 2,
                    Some(What::Handler(_)) => 3,
                    Some(What::Detoured) => 6,
                };
                self.serial += 1;
                let new = Handler {
                    serial: self.serial,
                    mark: 1 << (self.serial % 30),
                    pc,
                    sp,
                    stack: to,
                    at,
                    ..Handler::default()
                };
                let master = self.master();
                let mut now = self.now;
                let h = deliver(self, &mut now, master, stack, sp, OWN, new, fault);
                self.now = now;
                self.truth.push(Act {
                    what: What::Handler(h),
                    history: History::default(),
                    stack: to,
                    sp: at - 5,
                });
                if self.table.len() > 2 * self.truth.len() {
                    return Err(format!(
                        "{} levels for {} activations",
                        self.table.len(),
                        self.truth.len()
                    ));
                }
            }
            Event::Starts => {
                let What::Handler(h) = &mut self.truth[n - 1].what else {
                    unreachable!()
                };
                h.started = true;
            }
            Event::Returns | Event::Detour | Event::Step => {
                let What::Handler(h) = self.truth[n - 1].what else {
                    unreachable!()
                };
                let taken_in = self.taken_in();
                let (to, under) = self.code_at(n - 1);
                let pc = match event {
                    Event::Returns => h.pc,
                    Event::Step => h.pc + 4,
                    _ => 99,
                };
                let at = if matches!(event, Event::Returns) {
                    h.sp
                } else {
                    under
                };
                self.now = handler_returns(self, &h, pc, at, to, OWN, fault);
                self.truth.pop();
                if pc != h.pc && taken_in != 0 {
                    if !self.left.contains(&taken_in) {
                        return Err("a call left is not told".into());
                    }
                    // (the code gone to runs on, under the left call's frames)
                    let low = self
                        .truth
                        .iter()
                        .position(|a| matches!(a.what, What::Wait(_, w) if w.call == taken_in))
                        .unwrap();
                    let k = self.call_start(low);
                    self.truth.truncate(k);
                    self.truth.push(Act {
                        what: What::Detoured,
                        history: History::default(),
                        stack: to,
                        sp: under,
                    });
                } else if pc != h.pc
                    && (matches!(self.truth.last().map(|a| a.what), Some(What::Handler(u)) if !u.started)
                        || matches!(event, Event::Detour)
                            && matches!(self.truth.last().map(|a| a.what), Some(What::Entry)))
                {
                    // (a far changed `pc` out of a library function leaves it)
                    if matches!(self.truth.last().map(|a| a.what), Some(What::Entry)) {
                        self.truth.pop();
                    }
                    self.truth.push(Act {
                        what: What::Detoured,
                        history: History::default(),
                        stack: to,
                        sp: under,
                    });
                } else {
                    self.ran(n - 1, h.mark);
                }
            }
            Event::Gone(k) => {
                let What::Handler(h) = self.truth[n - 1].what else {
                    unreachable!()
                };
                let taken_in = self.taken_in();
                // (out of a wait, or out of a library function: past the whole call)
                let k = match self.truth[..n - 1].iter().rposition(
                    |a| matches!(a.what, What::Wait(_, w) if taken_in != 0 && w.call == taken_in),
                ) {
                    Some(i) => self.call_start(i),
                    None if n >= 2 && matches!(self.truth[n - 2].what, What::Entry) => k.min(n - 2),
                    None => k,
                };
                if !self.is_program(k) {
                    return Ok(false);
                }
                let (to, dest) = self.code_at(k);
                if dest == h.sp && to == self.code_at(n - 1).0 {
                    return Ok(false);
                }
                self.now = handler_returns(self, &h, 99, dest, to, OWN, fault);
                // (a jump from a context not taken in a wait leaves no call: the waits it passes are not told)
                if taken_in != 0 {
                    let low = self.truth[..n - 1]
                        .iter()
                        .position(|a| matches!(a.what, What::Wait(_, w) if w.call == taken_in))
                        .unwrap_or(k);
                    if self.truth[low..n - 1]
                        .iter()
                        .any(|a| matches!(a.what, What::Wait(_, w) if w.call == taken_in))
                        && !self.left.contains(&taken_in)
                    {
                        return Err("a call left is not told".into());
                    }
                }
                self.truth.truncate(k);
            }
            Event::Loads(j) => {
                let What::Handler(to) = self.truth[j].what else {
                    unreachable!()
                };
                let What::Handler(h) = self.truth[n - 1].what else {
                    unreachable!()
                };
                let (stack, _) = self.code_at(j);
                self.now = handler_returns(self, &h, to.pc, to.sp, stack, OWN, fault);
                self.drop_told(j, false)?;
                // (both handlers' runs are part of the interrupted call's history)
                self.ran(j, h.mark | to.mark);
            }
            Event::Longjmp(k) => {
                let (to, dest) = self.code_at(k);
                let now = jump(self, to, dest, OWN, Marks::default(), fault);
                self.now = now;
                self.drop_told(k, true)?;
            }
        }
        // (the code of a wait that goes on looks whether its call was left)
        if let Some(What::Wait(_, w)) = self.truth.last().map(|a| a.what) {
            if self.left.contains(&w.call) {
                return Err("a call that goes on is said to be left".into());
            }
        }
        self.check(fault)?;
        Ok(true)
    }

    fn check(&self, fault: Fault) -> Result<(), String> {
        let n = self.truth.len();
        let (stack, sp) = self.code_at(n);
        if self.now.place != self.place() {
            return Err(format!("at {:?}, not {:?}", self.now.place, self.place()));
        }
        if !self.is_program(n) && matches!(self.truth[n - 1].what, What::Entry | What::Wait(..)) {
            let history = self.truth[self.call_start(n - 1)].history;
            if self.now.history != history {
                return Err(format!("history {:?}, not {history:?}", self.now.history));
            }
        }
        for a in &self.truth {
            if let What::Wait(_, w) = a.what {
                if self.left.contains(&w.call) {
                    return Err("a call that is there is said to be left".into());
                }
            }
        }
        // (what a stop of the thread would find: the table, and the wait that runs)
        let mut seen = self.clone();
        prune(&mut seen, stack, sp, None, Some(OWN), fault);
        let current = match self.truth.last().map(|a| a.what) {
            Some(What::Wait(_, w)) => Some(w),
            _ => None,
        };
        let waits = || {
            self.truth.iter().filter_map(|a| match a.what {
                What::Wait(_, w) => Some(w),
                _ => None,
            })
        };
        let holds = holds_frames(&seen) || current.is_some_and(|w| w.holds_frames);
        if holds != waits().any(|w| w.holds_frames) {
            return Err(format!("frames held: {holds}"));
        }
        let counted = |w: &Wait| w.slot && counts(w.stack, OWN, Fault::None);
        let taken = slots(&seen, OWN, fault) + usize::from(current.is_some_and(|w| counted(&w)));
        if taken != waits().filter(counted).count() {
            return Err(format!("{taken} slots"));
        }
        let mask = masked(&seen) | current.and_then(|w| w.put_back).unwrap_or(0);
        if mask != waits().filter_map(|w| w.put_back).fold(0, |a, m| a | m) {
            return Err(format!("masks {mask:#x}"));
        }
        // (and the next signal's context is in the call it is really in)
        let master = self.master();
        let mut now = seen.now;
        let new = Handler {
            serial: u64::MAX,
            sp,
            stack,
            at: sp - 10,
            ..Handler::default()
        };
        let got = deliver(&mut seen, &mut now, master, stack, sp, OWN, new, fault).in_call;
        let mut i = n;
        while i > 0 && matches!(self.truth[i - 1].what, What::Handler(h) if !h.started) {
            i -= 1;
        }
        let call_at = |i: usize| {
            if i > 0 && matches!(self.truth[i - 1].what, What::Wait(..)) {
                self.call_of(i - 1)
            } else {
                0
            }
        };
        let in_call = match call_at(i) {
            0 => call_at(n),
            call => call,
        };
        if got != in_call {
            return Err(format!("taken in the call {got}, not {in_call}"));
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

/// Long runs, further than every sequence can be tried. The shortest that fails.
fn random(fault: Fault, runs: u32) -> Option<String> {
    let mut seed = 0x9e37_79b9_7f4a_7c15u64;
    let mut next = move || {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        seed
    };
    let mut shortest: Option<(String, Vec<Event>)> = None;
    for _ in 0..runs {
        let mut world = World::new();
        let mut path = Vec::new();
        let limit = shortest.as_ref().map_or(60, |(_, p)| p.len() - 1);
        for _ in 0..limit {
            let events = world.events();
            let event = events[next() as usize % events.len()];
            path.push(event);
            match world.step(event, fault) {
                Err(e) => {
                    shortest = Some((e, path.clone()));
                    break;
                }
                Ok(true) => {}
                Ok(false) => break,
            }
        }
    }
    shortest.map(|(e, path)| format!("{e}: {path:?}"))
}

const DEPTH: u32 = 7;

#[test]
fn the_rules_agree_with_what_runs() {
    let mut seen = 0;
    search(
        &World::new(),
        Fault::None,
        DEPTH,
        &mut Vec::new(),
        &mut seen,
    )
    .unwrap_or_else(|e| panic!("{e}"));
    println!("{seen} events at depth {DEPTH}");
}

#[test]
fn long_random_runs_agree() {
    if let Some(e) = random(Fault::None, 60_000) {
        panic!("{e}");
    }
}

#[test]
fn each_planted_fault_is_caught() {
    for fault in [
        Fault::KeepsTheWait,
        Fault::DoesNotTell,
        Fault::SeesUnstarted,
        Fault::NoSwitch,
        Fault::PcOnly,
        Fault::NoPrune,
        Fault::KeepsAlternate,
        Fault::AlternateOnlyForOwn,
        Fault::OtherAsOwn,
        Fault::PrunesLate,
        Fault::DropsHistory,
        Fault::KeepsReturnedWait,
        Fault::MissesWaitOverUnstarted,
        Fault::SwitchForgets,
        Fault::JumpDoesNotTell,
        Fault::StepLeaves,
        Fault::FarStays,
        Fault::CountsOtherStacks,
    ] {
        match random(fault, 100_000) {
            Some(e) => println!("{fault:?}: {e}"),
            None => panic!("{fault:?}: not caught"),
        }
    }
}

/// A program that jumps out of handlers for ever does not grow the table.
#[test]
fn jumps_for_ever_leave_the_table_as_it_was() {
    let mut world = World::new();
    let mut longest = 0;
    // (half the runs on a stack of the program's own making)
    for i in 0..100_000 {
        let elsewhere = i % 4 < 2;
        if elsewhere {
            for event in [
                Event::Signal { alternate: false },
                Event::Starts,
                Event::Elsewhere,
            ] {
                world.step(event, Fault::None).unwrap();
            }
        }
        for event in [
            Event::Wait(WaitKind::Server),
            Event::Signal {
                alternate: i % 2 == 0,
            },
            Event::Starts,
            Event::Signal { alternate: false },
            Event::Starts,
            // (to the program, past everything)
            if elsewhere {
                Event::Longjmp(1)
            } else if i % 3 == 0 {
                Event::Longjmp(0)
            } else {
                Event::Gone(0)
            },
        ] {
            world.step(event, Fault::None).unwrap();
            longest = longest.max(world.table.len());
        }
        if !world.truth.is_empty() {
            world.truth.clear();
            world.now = Marks::default();
        }
    }
    assert!(longest <= 6, "{longest}");
}

struct Plain {
    table: Vec<Level>,
    left: Vec<u64>,
}

impl Table for Plain {
    fn len(&self) -> usize {
        self.table.len()
    }
    fn get(&self, i: usize) -> Level {
        self.table[i]
    }
    fn set(&mut self, i: usize, level: Level) {
        self.table[i] = level;
    }
    fn truncate(&mut self, n: usize) {
        self.table.truncate(n);
    }
    fn push(&mut self, level: Level) {
        self.table.push(level);
    }
    fn leave(&mut self, call: u64) {
        self.left.push(call);
    }
}

/// Two of the program's stacks in one mapping: a jump on the upper one tells the lower one's call nothing, and its handler still
/// returns by its master.
#[test]
fn a_jump_between_stacks_of_one_mapping_leaves_no_call() {
    let mut t = Plain {
        table: Vec::new(),
        left: Vec::new(),
    };
    let own = Place {
        depth: 1,
        point: true,
        wait: 1,
    };
    let w = Wait {
        serial: 1,
        call: 1,
        slot: true,
        own,
        stack: OTHER,
        at: 900,
        ..Wait::default()
    };
    let mut now = Marks {
        place: own,
        history: History::default(),
    };
    let new = Handler {
        serial: 2,
        pc: 1,
        sp: 890,
        stack: OTHER,
        at: 800,
        ..Handler::default()
    };
    let h = deliver(&mut t, &mut now, Some(w), OTHER, 890, OWN, new, Fault::None);
    jump(&mut t, OTHER, 5000, OWN, Marks::default(), Fault::None);
    assert!(t.left.is_empty());
    let back = handler_returns(&mut t, &h, 1, 890, OTHER, OWN, Fault::None);
    assert_eq!(back.place, own);
}

/// Two of the program's stacks outside the thread's, each switching to the other from a handler over a wait, 10,000 times: the table
/// stays as long as two stacks need, and no kept call's place is ever counted.
#[test]
fn switches_for_ever_stay_bounded() {
    let mut t = Plain {
        table: Vec::new(),
        left: Vec::new(),
    };
    let stacks = [Stack(7), Stack(8)];
    let mut suspended: [Option<Handler>; 2] = [None, None];
    let mut serial = 0;
    let mut longest = 0;
    for i in 0..10_000 {
        let k = i % 2;
        // (stack `k` runs: its handler, if it was suspended in one, returns)
        if let Some(h) = suspended[k].take() {
            handler_returns(&mut t, &h, h.pc, h.sp, stacks[k], OWN, Fault::None);
        }
        // (one in seven is given up for good and a new user thread begins on the same memory)
        if i % 7 == 0 {
            suspended[k] = None;
        }
        serial += 2;
        let own = Place {
            depth: 1,
            point: true,
            wait: serial,
        };
        let w = Wait {
            serial,
            call: serial,
            slot: true,
            own,
            stack: stacks[k],
            at: 900,
            ..Wait::default()
        };
        let mut now = Marks {
            place: own,
            history: History::default(),
        };
        let new = Handler {
            serial: serial + 1,
            pc: 1,
            sp: 890,
            stack: stacks[k],
            at: 800,
            ..Handler::default()
        };
        suspended[k] = Some(deliver(
            &mut t,
            &mut now,
            Some(w),
            stacks[k],
            890,
            OWN,
            new,
            Fault::None,
        ));
        longest = longest.max(t.len());
        assert_eq!(slots(&t, OWN, Fault::None), 0);
    }
    assert!(longest <= 4, "{longest}");
}
