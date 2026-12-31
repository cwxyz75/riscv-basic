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
    Signal {
        alternate: bool,
    },
    Starts,
    Returns,
    /// A changed `pc`, to code that never comes back: the program's code at this many activations.
    Gone(usize),
    /// A changed `pc` at the same `sp`: a call that comes back, or a step over an instruction.
    Detour,
    /// Loads the context of the handler at this place.
    Loads(usize),
    Longjmp(usize),
}

const MAIN: (Stack, u64) = (Stack::Own, 1_000_000);
const ALTERNATE_TOP: u64 = 500_000;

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
        n == 0 || matches!(self.truth[n - 1].what, What::Handler(h) if h.started)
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
                if matches!(a.what, What::Handler(h) if h.started) {
                    e.push(Event::Loads(j));
                }
            }
        }
        e
    }

    /// The call whose wait the context of the handler on top was taken in, past handlers that had not started.
    fn taken_in(&self) -> u64 {
        let mut i = self.truth.len() - 1;
        while i > 0 && matches!(self.truth[i - 1].what, What::Handler(h) if !h.started) {
            i -= 1;
        }
        if i > 0 && matches!(self.truth[i - 1].what, What::Wait(..)) {
            self.call_of(i - 1)
        } else {
            0
        }
    }

    /// The history of the call whose code runs at `n` activations gets `ran`.
    fn ran(&mut self, n: usize, ran: u32) {
        if n > 0 && matches!(self.truth[n - 1].what, What::Entry | What::Wait(..)) {
            let i = self.call_start(n - 1);
            self.truth[i].history.ran |= ran;
        }
    }

    /// The activations from `n` up are gone: the calls with a wait among them must have been told.
    fn drop_told(&mut self, n: usize) -> Result<(), String> {
        for a in self.truth.iter().skip(n) {
            if let What::Wait(_, w) = a.what {
                if !self.left.contains(&w.call) {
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
            Event::Signal { alternate } => {
                let (to, at) = if alternate && stack != Stack::Alternate {
                    (Stack::Alternate, ALTERNATE_TOP)
                } else {
                    (stack, sp - 10)
                };
                let pc = match self.truth.last().map(|a| a.what) {
                    None => 4,
                    Some(What::Wait(..)) => 1,
                    Some(What::Entry) => 5,
                    Some(What::Handler(h)) if !h.started => 2,
                    Some(What::Handler(_)) => 3,
                };
                self.serial += 1;
                let new = Handler {
                    serial: self.serial,
                    pc,
                    sp,
                    stack: to,
                    at,
                    ..Handler::default()
                };
                let master = self.master();
                let mut now = self.now;
                let h = deliver(self, &mut now, master, stack, sp, new, fault);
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
                let serial = h.serial;
                starts(self, serial);
            }
            Event::Returns | Event::Detour => {
                let What::Handler(h) = self.truth[n - 1].what else {
                    unreachable!()
                };
                let taken_in = self.taken_in();
                let (to, under) = self.code_at(n - 1);
                let pc = if matches!(event, Event::Returns) {
                    h.pc
                } else {
                    99
                };
                let at = if matches!(event, Event::Returns) {
                    h.sp
                } else {
                    under
                };
                let mark = 1 << (h.serial % 30);
                self.now = handler_returns(self, &h, pc, at, to, mark, fault);
                self.truth.pop();
                if pc != h.pc && taken_in != 0 {
                    // (coming back is the end)
                    if !self.left.contains(&taken_in) {
                        return Err("a call left is not told".into());
                    }
                    return Ok(false);
                }
                self.ran(n - 1, mark);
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
                let mark = 1 << (h.serial % 30);
                self.now = handler_returns(self, &h, 99, dest, to, mark, fault);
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
                self.now = handler_returns(self, &h, to.pc, to.sp, stack, 1, fault);
                self.drop_told(j)?;
            }
            Event::Longjmp(k) => {
                let (to, dest) = self.code_at(k);
                let now = jump(self, to, dest, Marks::default(), fault);
                self.now = now;
                self.drop_told(k)?;
            }
        }
        // (the code of a wait that goes on looks whether its call was left)
        if let Some(What::Wait(_, w)) = self.truth.last().map(|a| a.what) {
            if self.left.contains(&w.call) {
                return Err("a call that goes on is said to be left".into());
            }
            let now = self.now;
            if now.place == w.own {
                wait_runs(self, &now, &w, fault);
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
        prune(&mut seen, stack, sp, false, fault);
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
        let taken = slots(&seen) + usize::from(current.is_some_and(|w| w.slot));
        if taken != waits().filter(|w| w.slot).count() {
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
        let got = deliver(&mut seen, &mut now, master, stack, sp, new, fault).in_call;
        let mut i = n;
        while i > 0 && matches!(self.truth[i - 1].what, What::Handler(h) if !h.started) {
            i -= 1;
        }
        let in_call = if i > 0 && matches!(self.truth[i - 1].what, What::Wait(..)) {
            self.call_of(i - 1)
        } else {
            0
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
    if let Some(e) = random(Fault::None, 300_000) {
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
        Fault::PrunesLate,
        Fault::DropsHistory,
        Fault::WaitKeepsEntry,
        Fault::JumpDoesNotTell,
        Fault::StepLeaves,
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
    for i in 0..100_000 {
        for event in [
            Event::Wait(WaitKind::Server),
            Event::Signal {
                alternate: i % 2 == 0,
            },
            Event::Starts,
            Event::Signal { alternate: false },
            Event::Starts,
            // (to the program, past everything)
            if i % 3 == 0 {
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
    assert!(longest <= 3, "{longest}");
}
