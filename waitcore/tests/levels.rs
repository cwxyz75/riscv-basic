//! The rules of `levels` against a reference that keeps what is really running, over every sequence of events to a bounded depth and
//! over long random ones.
//!
//! The reference is a proper stack of activations: the library functions, the waits and the handlers that are there, from which what
//! the thread's words ought to say is worked out. The records are memory: one stays believed until something is put over it. After
//! every event the words, healed as a stop of the thread would heal them, must say what the reference says.

use waitcore::levels::*;

#[derive(Clone, Copy, Debug, PartialEq)]
enum WaitKind {
    /// A server call of a cancellation point, its place to be parked in taken.
    Server,
    /// A condition variable's, for a time of the real-time clock.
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
    /// The program's code that a handler's changed `pc` went to.
    Detoured,
}

#[derive(Clone, Copy, Debug)]
struct Act {
    what: What,
    /// The words as this activation was made: what `setjmp` in the code under it found, or what a wait found.
    below: Words,
    /// The history of the call, if this is library code (a call's history is kept by its first activation).
    history: History,
    /// The lock this function took (0: not one).
    hold: u64,
    /// The mask that this wait puts back.
    put_back: Option<u64>,
    /// A wait that was made before a `fork`: its place to be parked in is the parent's.
    forked: bool,
    /// Where its code runs.
    stack: Stack,
    sp: u64,
}

#[derive(Clone)]
struct World {
    /// The handlers' records that are still in memory.
    memory: Vec<Handler>,
    /// The calls said to be left, by the serial of their outermost wait.
    left: Vec<u64>,
    now: Words,
    /// What is really running, the oldest first.
    truth: Vec<Act>,
    serial: u64,
    /// The program has jumped where nothing saw it.
    unseen: bool,
    kept: Kept,
    /// Where each handler's record was put, which its name says whether or not it is still there.
    addresses: Vec<(u64, Stack, u64)>,
    /// The thread's blocked set.
    mask: u64,
    forks: u32,
}

impl Records for World {
    fn handler(&self, serial: u64) -> Option<Handler> {
        self.memory.iter().find(|h| h.serial == serial).copied()
    }
    fn leave(&mut self, call: u64) {
        self.left.push(call);
    }
    fn kept(&self) -> Kept {
        self.kept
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
    /// ... with another mask in its context.
    Edits,
    /// A changed `pc` and `sp`, to code that never comes back: the program's code at this many activations.
    Gone(usize),
    /// A changed `pc` at the same `sp`, far off: the way out to a recovery point.
    Detour,
    /// A changed `pc` at the same `sp`, one instruction on.
    Step,
    /// Loads the context of the handler at this place.
    Loads(usize),
    Longjmp(usize),
    /// A jump in the program's own assembly, which the library does not see.
    AsmJump(usize),
    /// The thread calls `fork`, and this is the child.
    Fork,
    /// The signal thread comes to act on the thread's words (a cancellation).
    Cancel,
}

const MAIN: (Stack, u64) = (Stack::Own, 1_000_000);
const ALTERNATE_TOP: u64 = 500_000;
const OTHER_TOP: u64 = 2_000_000;

impl World {
    fn new() -> Self {
        World {
            memory: Vec::new(),
            left: Vec::new(),
            now: Words::default(),
            truth: Vec::new(),
            serial: 0,
            unseen: false,
            kept: Kept::default(),
            addresses: Vec::new(),
            mask: 0,
            forks: 0,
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

    /// A new activation, over whatever was in that memory.
    fn push(&mut self, what: What, stack: Stack, sp: u64, below: Words) {
        self.truth.push(Act {
            what,
            below,
            hold: 0,
            history: History::default(),
            put_back: self.now.place.put_back,
            forked: false,
            stack,
            sp,
        });
    }

    fn overwrite(&mut self, stack: Stack, from: u64) {
        self.memory.retain(|h| h.stack != stack || h.at >= from);
    }

    fn place(&self) -> Place {
        match self.truth.last().map(|a| a.what) {
            Some(What::Entry) => Place {
                depth: 1,
                ..Place::default()
            },
            Some(What::Wait(kind, w)) => Place {
                depth: 1,
                point: kind == WaitKind::Server,
                wait: w.serial,
                put_back: self.truth.last().unwrap().put_back,
            },
            _ => Place::default(),
        }
    }

    fn under(&self) -> Under {
        // (a function's lock is taken as it is entered, and given back as it is left)
        let holds = self
            .truth
            .iter()
            .rev()
            .find_map(|a| (a.hold != 0).then_some(a.hold));
        let mut u = Under {
            holds: holds.unwrap_or(0),
            ..Under::default()
        };
        for (i, a) in self.truth.iter().enumerate() {
            match a.what {
                What::Wait(kind, w) => {
                    u.calling |= kind == WaitKind::Server;
                    u.slots += u32::from(kind == WaitKind::Server && !a.forked);
                    u.clocks += u32::from(kind == WaitKind::Library);
                    if kind == WaitKind::Masked {
                        u.masked |= 1 << (w.serial % 60);
                    }
                }
                What::Entry => u.clocks += 1,
                // (a handler over a library function's frames)
                What::Handler(h) => {
                    let _ = i;
                    u.calling |= h.saved.place.depth > 0;
                }
                _ => {}
            }
        }
        u.slots |= self.generation();
        u
    }

    /// Which `fork` child this is, as the words' count of places says it.
    fn generation(&self) -> u32 {
        self.forks << 16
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

    /// The outermost wait's serial of the call whose wait is at `n` activations (0: not a wait).
    fn call_at(&self, n: usize) -> u64 {
        match n.checked_sub(1).map(|i| self.truth[i].what) {
            Some(What::Wait(_, w)) => w.call,
            _ => 0,
        }
    }

    /// The call whose wait a context taken at `n` activations is in, past handlers that have not started.
    fn context_in(&self, n: usize) -> u64 {
        let mut i = n;
        while i > 0 && matches!(self.truth[i - 1].what, What::Handler(h) if !h.started) {
            i -= 1;
        }
        match self.call_at(i) {
            0 => self.call_at(n),
            call => call,
        }
    }

    /// Whether the program may jump to the code at `k` activations where nothing restores the words: what is left behind is on the
    /// thread's own stack or the alternate one, where it is found by its address.
    fn unseen_from(&self, k: usize) -> bool {
        self.code_at(k).0 != Stack::Other
            && self.code_at(self.truth.len()).0 != Stack::Other
            && self.truth[k..].iter().all(|a| a.stack != Stack::Other)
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
            ]);
            // (after an unseen jump the words are healed only from above the records left, on the same stack: code that first goes
            // further down, or to another stack, keeps them until it is back)
            let mut healed = self.clone();
            healed.heal(Fault::None);
            // (unless the innermost handler left is one the block names: a record further down that is written over is found again
            // by it)
            // (by what the block is to name, not by what it does: the one under the innermost record, and the outermost)
            let under = self.handler(self.now.top).map(|h| h.saved.top);
            let named = self
                .handlers()
                .next()
                .is_none_or(|s| Some(s) == under || s == self.kept.first);
            if !self.unseen || healed.now == self.now || named {
                e.push(Event::Deeper);
            }
            if (!self.unseen || healed.now == self.now) && n > 0 && self.code_at(n).0 == Stack::Own
            {
                e.push(Event::Elsewhere);
            }
            e.extend((0..n).filter(|&k| self.is_program(k)).map(Event::Longjmp));
            e.extend(
                (0..n)
                    .filter(|&k| self.is_program(k) && self.unseen_from(k))
                    .map(Event::AsmJump),
            );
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
        if self.unseen {
            e.push(Event::Cancel);
        }
        if !self.unseen && self.truth.iter().any(|a| !a.forked) {
            e.push(Event::Fork);
        }
        e.push(Event::Signal { alternate: false });
        e.push(Event::Signal { alternate: true });
        if matches!(top, Some(What::Handler(h)) if h.started) {
            e.extend([Event::Returns, Event::Edits, Event::Detour, Event::Step]);
            e.extend(
                (0..n)
                    .filter(|&k| self.is_program(k) && self.unseen_from(k))
                    .map(Event::Gone),
            );
            for (j, a) in self.truth.iter().enumerate().take(n - 1) {
                if matches!(a.what, What::Handler(h) if h.started) {
                    e.push(Event::Loads(j));
                }
            }
        }
        e
    }

    /// The history of the call whose code runs at `n` activations gets `ran`.
    fn ran(&mut self, n: usize, ran: u32) {
        if n > 0 && matches!(self.truth[n - 1].what, What::Entry | What::Wait(..)) {
            let i = self.call_start(n - 1);
            self.truth[i].history.ran |= ran;
        }
    }

    fn master(&self) -> Option<Wait> {
        self.truth.iter().rev().find_map(|a| match a.what {
            What::Wait(_, w) if w.serial == self.now.place.wait => Some(w),
            _ => None,
        })
    }

    fn heal(&mut self, fault: Fault) {
        let (stack, sp) = self.code_at(self.truth.len());
        let mut now = self.now;
        let top = now.top;
        heal(self, &mut now, stack, sp, fault);
        if now.top != top {
            let under = self.handler(now.top).map_or(0, |h| h.saved.top);
            self.kept.at(now.top, under);
        }
        self.now = now;
    }

    /// The handler records that the program's code at this place runs over, the innermost first.
    fn handlers(&self) -> impl Iterator<Item = u64> + '_ {
        self.truth.iter().rev().filter_map(|a| match a.what {
            What::Handler(h) => Some(h.serial),
            _ => None,
        })
    }

    fn ended(&mut self) {
        let top = self.now.top;
        let under = self.handler(top).map_or(0, |h| h.saved.top);
        self.kept.at(top, under);
    }

    /// Do `event`. `Err`: what the rules got wrong. `Ok(false)`: nothing follows.
    fn step(&mut self, event: Event, fault: Fault) -> Result<bool, String> {
        let n = self.truth.len();
        let (stack, sp) = self.code_at(n);
        match event {
            Event::Enter => {
                // (an outermost entry)
                self.heal(fault);
                let below = self.now;
                self.now.place.depth = 1;
                self.now.history = History::default();
                self.serial += 1;
                self.now.under.holds = self.serial;
                // (and something counted of what it does, as a wait for a time would)
                self.now.under.clocks += 1;
                self.overwrite(stack, sp);
                self.push(What::Entry, stack, sp - 5, below);
                self.truth.last_mut().unwrap().hold = self.serial;
            }
            Event::Exit => {
                let a = self.truth.pop().unwrap();
                self.now.under.holds = a.below.under.holds;
                self.now.under.clocks = a.below.under.clocks;
                self.now.place = Place::default();
                self.now.history = History::default();
            }
            Event::Fork => {
                self.forks += 1;
                self.now.under.slots = self.generation();
                for a in &mut self.truth {
                    a.forked = true;
                }
            }
            Event::Cancel => {
                let top = self.now.top;
                let stale = self
                    .addresses
                    .iter()
                    .rev()
                    .find(|a| a.0 == top)
                    .is_some_and(|&(_, on, at)| looks(&self.now, at, on, stack, sp, fault));
                if stale {
                    self.heal(fault);
                }
                // (a record the program's own use wrote over, deeper than the code now is, is not seen by address)
                if self.under().calling || !self.is_program(n) {
                    return Ok(true);
                }
                if self.now.under.calling && self.handler(self.now.top).is_some() {
                    return Err("a cancellation never acts".into());
                }
            }
            Event::Wait(kind) => {
                let outer = match self.truth.last().map(|a| a.what) {
                    Some(What::Wait(_, o)) => Some(o),
                    _ => None,
                };
                if self.is_program(n) {
                    self.heal(fault);
                    self.now.history = History::default();
                }
                self.serial += 1;
                let serial = self.serial;
                let before = self.now;
                let if_left = program(self, before.top);
                let _ = outer.map(|o| debug_assert_eq!(o.if_left.top, if_left.top));
                let w = Wait {
                    serial,
                    call: outer.map_or(serial, |o| o.call),
                    if_left,
                };
                self.now.place = Place {
                    depth: 1,
                    point: kind == WaitKind::Server,
                    wait: serial,
                    put_back: before
                        .place
                        .put_back
                        .or((kind == WaitKind::Masked).then_some(1 << (serial % 60))),
                };
                self.now.under.calling |= kind == WaitKind::Server;
                self.now.under.slots += u32::from(kind == WaitKind::Server);
                self.now.under.clocks += u32::from(kind == WaitKind::Library);
                if kind == WaitKind::Masked {
                    self.now.under.masked |= 1 << (serial % 60);
                    self.mask = 1 << (serial % 60) | 1 << 62;
                }
                self.overwrite(stack, sp);
                self.push(What::Wait(kind, w), stack, sp - 5, before);
            }
            Event::WaitReturns => {
                let a = self.truth.pop().unwrap();
                wait_returns(&mut self.now, a.below, fault);
                // (a mask said of the call's wait inside stands for the one around it)
                if let Some(o) = self.truth.last_mut() {
                    if o.put_back.is_some() && a.below.place.put_back.is_some() {
                        o.put_back = a.put_back;
                    }
                }
                if self.is_program(self.truth.len()) {
                    self.now.history = History::default();
                }
                if let (None, Some(m)) = (self.now.place.put_back, a.put_back) {
                    self.mask = m;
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
                // (what is called writes over what was there)
                self.overwrite(stack, sp);
                self.truth[n - 1].sp -= 3;
            }
            Event::Elsewhere => {
                self.truth[n - 1].stack = Stack::Other;
                self.truth[n - 1].sp = OTHER_TOP - 100 * n as u64;
            }
            Event::Signal { alternate } => {
                self.heal(fault);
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
                    then: self.mask,
                    ..Handler::default()
                };
                let master = self.master();
                let below = self.now;
                let mut now = self.now;
                let h = deliver(self, &mut now, master, new, fault);
                self.now = now;
                // (the signal thread names only the outermost: the thread names the rest as the frame's record is filled in)
                if h.saved.top == 0 {
                    self.kept.first = h.serial;
                }
                self.addresses.push((h.serial, to, at));
                self.mask |= 1 << (self.serial % 30);
                if to == Stack::Alternate && stack != Stack::Alternate {
                    self.overwrite(to, u64::MAX);
                } else {
                    self.overwrite(to, sp);
                }
                self.memory.push(h);
                self.push(What::Handler(h), to, at - 5, below);
            }
            Event::Starts => {
                let What::Handler(h) = &mut self.truth[n - 1].what else {
                    unreachable!()
                };
                h.started = true;
                let serial = h.serial;
                if fault != Fault::NeverNamed {
                    let under = self.handler(serial).map_or(0, |h| h.saved.top);
                    self.kept.at(serial, under);
                }
                for m in &mut self.memory {
                    if m.serial == serial {
                        m.started = true;
                    }
                }
            }
            Event::Returns | Event::Edits | Event::Detour | Event::Step => {
                let What::Handler(h) = self.truth[n - 1].what else {
                    unreachable!()
                };
                let taken_in = self.context_in(n - 1);
                let (to, under) = self.code_at(n - 1);
                let pc = match event {
                    Event::Returns | Event::Edits => h.pc,
                    Event::Step => h.pc + 4,
                    _ => 99,
                };
                let at = if pc == h.pc { h.sp } else { under };
                // (the context's mask: as it was, or changed)
                let was = h.saved.place.put_back.unwrap_or(h.then);
                let mask = if matches!(event, Event::Edits) {
                    was ^ 1 << 63
                } else {
                    was
                };
                let mut now = self.now;
                let got = handler_returns(self, &mut now, &h, pc, at, to, mask, fault);
                self.now = now;
                self.ended();
                self.truth.pop();
                // (in the wait the context was taken in, the thread keeps that wait's mask; anywhere else it has the context's)
                let want = if pc == h.pc && h.saved.place.put_back.is_some() {
                    h.then
                } else {
                    mask
                };
                if got != want {
                    return Err(format!("mask {got:#x}, not {want:#x}"));
                }
                self.mask = got;
                // (the wait the context was taken in puts back what the context now says)
                if pc == h.pc && h.saved.place.put_back.is_some() {
                    if let Some(a) = self.truth.iter_mut().rev().find(
                        |a| matches!(a.what, What::Wait(_, w) if w.serial == h.saved.place.wait),
                    ) {
                        a.put_back = Some(mask);
                    }
                }
                let below = self.truth.last().map(|a| a.what);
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
                    let now = self.now;
                    self.push(What::Detoured, to, under, now);
                } else if pc != h.pc
                    && (matches!(below, Some(What::Handler(u)) if !u.started)
                        || matches!(event, Event::Detour) && matches!(below, Some(What::Entry)))
                {
                    // (a far changed `pc` out of a library function leaves it)
                    if matches!(below, Some(What::Entry)) {
                        self.truth.pop();
                    }
                    let now = self.now;
                    self.push(What::Detoured, to, under, now);
                } else {
                    self.ran(n - 1, h.mark);
                }
            }
            Event::Gone(k) => {
                let What::Handler(h) = self.truth[n - 1].what else {
                    unreachable!()
                };
                let taken_in = self.context_in(n - 1);
                // (out of a wait, or out of a library function: past the whole call)
                let k = match self.truth[..n - 1].iter().position(
                    |a| matches!(a.what, What::Wait(_, w) if taken_in != 0 && w.call == taken_in),
                ) {
                    Some(i) => k.min(self.call_start(i)),
                    None if n >= 2 && matches!(self.truth[n - 2].what, What::Entry) => k.min(n - 2),
                    None => k,
                };
                if !self.is_program(k) {
                    return Ok(false);
                }
                let (_, dest) = self.code_at(k);
                if dest == h.sp {
                    return Ok(false);
                }
                let (to, _) = self.code_at(k);
                let mut now = self.now;
                self.mask = handler_returns(self, &mut now, &h, 99, dest, to, 0, fault);
                self.now = now;
                self.ended();
                if taken_in != 0 && !self.left.contains(&taken_in) {
                    return Err("a call left is not told".into());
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
                // (the context's mask is left as the handler that loads found it)
                let mask = h.saved.place.put_back.unwrap_or(h.then) ^ 1 << 61;
                let mut now = self.now;
                let got = handler_returns(self, &mut now, &h, to.pc, to.sp, stack, mask, fault);
                self.now = now;
                self.ended();
                let want = if to.saved.place.put_back.is_some() {
                    to.then
                } else {
                    mask
                };
                if got != want {
                    return Err(format!("mask {got:#x}, not {want:#x}"));
                }
                self.mask = got;
                // (the wait that the loaded context is in puts back what the context said)
                if to.saved.place.put_back.is_some() {
                    if let Some(a) = self.truth[..j].iter_mut().rev().find(
                        |a| matches!(a.what, What::Wait(_, w) if w.serial == to.saved.place.wait),
                    ) {
                        a.put_back = Some(mask);
                    }
                }
                // (the calls that the context loaded is in go on; the others above it are left)
                let goes_on = to.in_call.call;
                if self.truth.iter().skip(j).any(
                    |a| matches!(a.what, What::Wait(_, w) if w.call != goes_on && !self.left.contains(&w.call)),
                ) {
                    return Err("a call is left and not told".into());
                }
                self.truth.truncate(j);
                // (both handlers' runs are part of the interrupted call's history)
                self.ran(j, h.mark | to.mark);
            }
            Event::Longjmp(k) => {
                let saved = if k < n { self.truth[k].below } else { self.now };
                jump(&mut self.now, saved, fault);
                self.ended();
                self.truth.truncate(k);
            }
            Event::AsmJump(k) => {
                self.unseen = true;
                // (the words stay the handler's, but the code is the program's: at depth 0)
                self.truth.truncate(k);
                self.now.place = Place::default();
                self.now.history = History::default();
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
        for a in &self.truth {
            if let What::Wait(_, w) = a.what {
                if self.left.contains(&w.call) {
                    return Err("a call that is there is said to be left".into());
                }
            }
        }
        // (what a stop of the thread finds)
        let mut seen = self.clone();
        seen.heal(fault);
        if seen.now.place != self.place() {
            return Err(format!("at {:?}, not {:?}", seen.now.place, self.place()));
        }
        if seen.now.under != self.under() {
            return Err(format!(
                "under {:?}, not {:?}",
                seen.now.under,
                self.under()
            ));
        }
        if !self.is_program(n) && matches!(self.truth[n - 1].what, What::Entry | What::Wait(..)) {
            let history = self.truth[self.call_start(n - 1)].history;
            if seen.now.history != history {
                return Err(format!("history {:?}, not {history:?}", seen.now.history));
            }
        }
        if let Some(h) = seen.handler(seen.now.top) {
            let live = self
                .truth
                .iter()
                .any(|a| matches!(a.what, What::Handler(l) if l.serial == h.serial));
            if !live {
                return Err(format!("the handler {} is gone and on the chain", h.serial));
            }
        }
        // (and the next signal's context is in the call it is really in)
        let master = seen.master();
        let mut now = seen.now;
        let new = Handler {
            serial: u64::MAX,
            ..Handler::default()
        };
        let got = deliver(&seen, &mut now, master, new, fault).in_call.call;
        let in_call = self.context_in(n);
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
        Fault::KeepsDepth,
        Fault::KeepsPoint,
        Fault::KeepsWait,
        Fault::KeepsPutBack,
        Fault::KeepsHistory,
        Fault::KeepsCalling,
        Fault::KeepsSlots,
        Fault::KeepsMasked,
        Fault::KeepsClocks,
        Fault::KeepsTop,
        Fault::StaysInTheWait,
        Fault::DoesNotTell,
        Fault::SeesUnstarted,
        Fault::MissesWaitOverUnstarted,
        Fault::NoSwitch,
        Fault::PcOnly,
        Fault::SwitchForgets,
        Fault::StepLeaves,
        Fault::FarStays,
        Fault::NoHeal,
        Fault::KeepsAlternate,
        Fault::NoMark,
        Fault::WaitForgets,
        Fault::LosesEdit,
        Fault::HealsLate,
        Fault::LosesChain,
        Fault::NeverLooks,
        Fault::WrongWaitMask,
        Fault::PutsBackParentsSlots,
        Fault::NeverNamed,
    ] {
        match random(fault, 100_000) {
            Some(e) => println!("{fault:?}: {e}"),
            None => panic!("{fault:?}: not caught"),
        }
    }
}

/// A program that jumps out of handlers for ever, by each way there is, has its words as it began with every time.
#[test]
fn jumps_for_ever_leave_the_words_as_they_were() {
    let mut world = World::new();
    for i in 0..100_000 {
        for event in [
            Event::Wait(WaitKind::Server),
            Event::Signal {
                alternate: i % 2 == 0,
            },
            Event::Starts,
            Event::Signal { alternate: false },
            Event::Starts,
            match i % 3 {
                0 => Event::Longjmp(0),
                1 => Event::Gone(0),
                _ => Event::AsmJump(0),
            },
        ] {
            world.step(event, Fault::None).unwrap();
        }
        world.heal(Fault::None);
        world.truth.clear();
        assert_eq!(world.now, Words::default(), "round {i}");
    }
}

/// Two of the program's stacks in one mapping: running on the upper one finds nothing of the lower one gone.
#[test]
fn nothing_is_found_gone_on_a_stack_of_the_programs_own() {
    let h = Handler {
        serial: 1,
        stack: Stack::Other,
        at: 800,
        ..Handler::default()
    };
    let mut world = World::new();
    world.memory.push(h);
    let mut now = Words {
        top: 1,
        ..Words::default()
    };
    heal(&world, &mut now, Stack::Other, 5000, Fault::None);
    assert_eq!(now.top, 1);
    heal(&world, &mut now, Stack::Other, 5000, Fault::HealsAnyStack);
    assert_eq!(now.top, 0);
}

/// A handler's exit that is seen heals at once, so that code which then goes far down and writes over the records leaves nothing
/// stale; and a record written over before an unseen jump is healed stops nothing.
#[test]
fn exits_then_running_deep_leave_nothing() {
    for event in [Event::Gone(0), Event::AsmJump(0)] {
        let mut world = World::new();
        for round in 0..5 {
            for e in [
                Event::Wait(WaitKind::Server),
                Event::Signal { alternate: false },
                Event::Starts,
                Event::Signal { alternate: false },
                Event::Starts,
                event,
            ] {
                world.step(e, Fault::None).unwrap();
            }
            // (deeper than everything, over the records)
            world.memory.clear();
            world.heal(Fault::None);
            assert_eq!(world.now, Words::default(), "{event:?}, round {round}");
        }
    }
}

/// A record written over before the words were healed: what it said lay under it is gone with it.
#[test]
fn a_record_written_over_stops_no_healing() {
    let world = World::new();
    let stale = Words {
        under: Under {
            calling: true,
            slots: 1,
            ..Under::default()
        },
        top: 1,
        ..Words::default()
    };
    let mut now = stale;
    heal(&world, &mut now, Stack::Own, 5000, Fault::None);
    assert_eq!(now, Words::default());
    now = stale;
    heal(&world, &mut now, Stack::Own, 5000, Fault::KeepsUnread);
    assert_eq!(now, stale);
}

/// Records are written over in no order that can be counted on: an older one may be gone while newer ones, popped, are still
/// there to be read, and the block still names one of those.
#[test]
fn a_heal_ends_though_an_older_record_is_gone_and_newer_are_not() {
    let mut world = World::new();
    for _ in 0..3 {
        for event in [Event::Signal { alternate: false }, Event::Starts] {
            world.step(event, Fault::None).unwrap();
        }
    }
    world.step(Event::AsmJump(0), Fault::None).unwrap();
    let oldest = world.memory.iter().map(|h| h.serial).min().unwrap();
    world.memory.retain(|h| h.serial != oldest);
    world.heal(Fault::None);
    assert_eq!(world.now, Words::default());
}
