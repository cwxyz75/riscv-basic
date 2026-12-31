//! What a thread has on its stacks that a signal handler can leave, the **levels**: the waits and the handlers. The library keeps the
//! record of each in the frame of the code that makes it (its **master** copy), and enters a copy in the thread's **table** only when
//! a handler is about to run over it. Every mark is put back as a whole value that a level carries, never counted up and down. The
//! table is only for looking at what lies below; nothing that a return needs is only there.
//!
//! The rules:
//! 1. **A handler returns to its context** ([`handler_returns`], `pc` and `sp` as taken): the marks are those the context was taken
//!    with, plus the handler's own mark in the call's history.
//! 2. **A handler returns elsewhere**: where it goes is, in this order: another live handler's context (a switch to an outer one:
//!    that context's state, with both handlers' marks); else, if the context was taken in a wait, past that call, which is left for
//!    good; else, if it was taken inside a library function, `sp` is unchanged and the new `pc` is at most [`STEP`] bytes ahead, on in
//!    that function (a fault's handler that steps over an instruction); else the program's own code.
//! 3. **A wait's code, however control came to it**, looks whether its call was left before it goes on. A wait returned into is no
//!    longer in the table: the table holds only what lies *under* the code that runs.
//! 4. **A level below the running stack pointer, on the same stack, is gone** ([`prune`]), and so is one on the alternate stack while
//!    the code is not. A level gone leaves the table; a handler of it that returns after all still returns by its master.
//!
//! A `longjmp` is [`jump`]: it prunes, and on the thread's own and alternate stacks the calls whose waits go are left.
//!
//! **A handler whose first instruction has not run** is looked through: a context taken then was, to the program, taken where that
//! handler's was ([`deliver`]); the wait that runs is entered all the same.
//!
//! The library's part, which the model takes as given: the table's `get` reads a handler's `started` from its master (the handler's
//! own code writes it there, with one store); a master is checked (a mark and its serial) before `left` is written into it; the
//! thread's own writes to the table are made with its library depth raised; and a wait made inside another of the same call carries
//! the outer one's `holds_frames`, `slot` and `put_back`.

/// What says where the code that runs is. Put back whole.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub struct Place {
    /// How many library entries the code is inside.
    pub depth: u32,
    /// It is in a cancellation point.
    pub point: bool,
    /// The wait whose code runs (its serial; 0: none).
    pub wait: u64,
}

/// What a library call has been through: it grows while the call goes on, and no rule but a return to a context sets it.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub struct History {
    /// What handlers have run.
    pub ran: u32,
    /// The call has had an effect.
    pub effect: u32,
    /// The cancellation bits of the call that are history: acting, has moved data.
    pub cancel: u32,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub struct Marks {
    pub place: Place,
    pub history: History,
}

/// How far ahead a changed `pc` may be for it to be a step over an instruction and not a way out.
pub const STEP: u64 = 16;

/// Which stack a record or a stack pointer is on: the identity of its mapping (the alternate stack's is [`Stack::ALTERNATE`]).
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub struct Stack(pub u64);

impl Stack {
    pub const ALTERNATE: Stack = Stack(u64::MAX);
}

/// A wait: a server call's, a library lock's or condition's, a sleep's.
#[derive(Clone, Copy, Debug, Default)]
pub struct Wait {
    /// Unique in the thread, never used again (never 0).
    pub serial: u64,
    /// The serial of the outermost wait of the same public call (its own, if it is that one): left together.
    pub call: u64,
    /// Frames of the library that a cancellation must not skip are under whatever runs above this wait.
    pub holds_frames: bool,
    /// A kept call's place is taken.
    pub slot: bool,
    /// The call waits under a mask of its own: the mask it puts back.
    pub put_back: Option<u64>,
    /// Where the wait's own code is.
    pub own: Place,
    /// Where the record lies.
    pub stack: Stack,
    pub at: u64,
}

/// A handler that runs.
#[derive(Clone, Copy, Debug, Default)]
pub struct Handler {
    pub serial: u64,
    /// Its first instruction has run.
    pub started: bool,
    /// What its run adds to the history of a call it interrupted.
    pub mark: u32,
    /// The marks when its context was taken.
    pub taken: Marks,
    /// The call whose wait the context was taken in (0: none).
    pub in_call: u64,
    /// The context's `pc` and `sp`, which tell it from every other live one.
    pub pc: u64,
    pub sp: u64,
    /// Where the record lies.
    pub stack: Stack,
    pub at: u64,
}

#[derive(Clone, Copy, Debug)]
pub enum Level {
    Wait(Wait),
    Handler(Handler),
}

/// The thread's table: the levels that have a handler running over them, the handlers included, the oldest first.
pub trait Table {
    fn len(&self) -> usize;
    fn is_empty(&self) -> bool {
        self.len() == 0
    }
    fn get(&self, i: usize) -> Level;
    fn set(&mut self, i: usize, level: Level);
    /// Keep the first `n`.
    fn truncate(&mut self, n: usize);
    /// The table has room ([`deliver`] is called only with room for two).
    fn push(&mut self, level: Level);
    /// The call whose outermost wait is `call` is left for good: its code must not go on. (Said in its master record.)
    fn leave(&mut self, call: u64);
}

/// A fault planted by the model's test, to see that it is caught. The library passes [`Fault::None`].
#[doc(hidden)]
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Fault {
    None,
    /// A changed `pc` goes on in the wait its context was taken in.
    KeepsTheWait,
    /// The call is left but not told.
    DoesNotTell,
    /// A handler that has not started is not looked through.
    SeesUnstarted,
    /// A switch to an outer context is not recognised.
    NoSwitch,
    /// Contexts are told apart by their `pc` alone.
    PcOnly,
    /// Nothing is found gone by its place on the stack.
    NoPrune,
    /// Levels on the alternate stack stay though the code is off it.
    KeepsAlternate,
    /// ... unless the code is on the thread's own stack.
    AlternateOnlyForOwn,
    /// Levels on a stack that is not the thread's own are pruned by their address alone.
    OtherAsOwn,
    /// Only a stop or a new level prunes, not the transfer itself.
    PrunesLate,
    /// A return to the context drops the call's history.
    DropsHistory,
    /// A wait returned into stays in the table.
    KeepsReturnedWait,
    /// A wait made over an unstarted handler is not entered.
    MissesWaitOverUnstarted,
    /// A switch to an outer context forgets the handlers' marks.
    SwitchForgets,
    /// A jump does not leave the calls whose waits go.
    JumpDoesNotTell,
    /// A step over an instruction inside a library function leaves the function.
    StepLeaves,
    /// Any changed `pc` with `sp` unchanged stays in the library function.
    FarStays,
    /// The kept calls' places are counted on every stack.
    CountsOtherStacks,
}

fn is_gone(at: u64, on: Stack, stack: Stack, sp: u64, own: Option<Stack>, fault: Fault) -> bool {
    let same = on == stack || (fault == Fault::OtherAsOwn && on != Stack::ALTERNATE);
    let off_alternate = on == Stack::ALTERNATE
        && stack != Stack::ALTERNATE
        && fault != Fault::KeepsAlternate
        && !(fault == Fault::AlternateOnlyForOwn && own != Some(stack));
    (same && at < sp) || off_alternate
}

/// Rule 4: the code that runs is at `sp` on `stack`: the levels gone leave the table. `leaving`: a jump, with the thread's own stack:
/// the calls of the waits gone from it or from the alternate stack are left. (On another stack two of the program's own may share one
/// mapping, so nothing is told there.)
pub fn prune(
    t: &mut impl Table,
    stack: Stack,
    sp: u64,
    leaving: Option<Stack>,
    own: Option<Stack>,
    fault: Fault,
) {
    if fault == Fault::NoPrune {
        return;
    }
    let mut kept = 0;
    for i in 0..t.len() {
        let l = t.get(i);
        let (at, on) = match l {
            Level::Wait(w) => (w.at, w.stack),
            Level::Handler(h) => (h.at, h.stack),
        };
        if is_gone(at, on, stack, sp, own, fault) {
            if let (Some(own), Level::Wait(w)) = (leaving, l) {
                if on == own || on == Stack::ALTERNATE {
                    t.leave(w.call);
                }
            }
        } else {
            t.set(kept, l);
            kept += 1;
        }
    }
    t.truncate(kept);
}

fn find(t: &impl Table, serial: u64) -> Option<usize> {
    (0..t.len()).rev().find(|&i| match t.get(i) {
        Level::Wait(w) => w.serial == serial,
        Level::Handler(h) => h.serial == serial,
    })
}

/// A handler is to run over the code at `sp` on `stack`, whose words are `now`; `wait` is the record of the wait `now.place.wait`
/// names. `own` is the thread's own stack. `new` has its `serial`, `mark`, `pc`, `sp`, `stack` and `at`. The answer is its record,
/// entered in the table with what it needs there; the handler's code starts with clean words.
#[allow(clippy::too_many_arguments)]
pub fn deliver(
    t: &mut impl Table,
    now: &mut Marks,
    wait: Option<Wait>,
    stack: Stack,
    sp: u64,
    own: Stack,
    mut new: Handler,
    fault: Fault,
) -> Handler {
    prune(t, stack, sp, None, Some(own), fault);
    // (a context taken before a handler's first instruction was, to the program, taken where that handler's was: what each
    // unstarted one says is inherited, so the top one says it for all)
    let unstarted = match t.len().checked_sub(1).map(|i| t.get(i)) {
        Some(Level::Handler(h)) if !h.started && fault != Fault::SeesUnstarted => Some(h.in_call),
        _ => None,
    };
    // (the wait that runs is under the handler whatever its context says)
    let missed = fault == Fault::MissesWaitOverUnstarted && unstarted.is_some();
    let current = match wait {
        Some(w) if w.serial == now.place.wait && !missed => {
            // (never there already: a wait returned into left the table)
            debug_assert!(fault != Fault::None || find(t, w.serial).is_none());
            t.push(Level::Wait(w));
            w.call
        }
        _ => 0,
    };
    new.started = false;
    new.taken = *now;
    new.in_call = match unstarted {
        Some(call) if call != 0 => call,
        _ => current,
    };
    t.push(Level::Handler(new));
    *now = Marks::default();
    new
}

/// Leave the call `call`: it is told, and its waits and all over the lowest of them leave the table.
fn leave_call(t: &mut impl Table, call: u64, fault: Fault) {
    if fault != Fault::DoesNotTell {
        t.leave(call);
    }
    let lowest = (0..t.len()).find(|&i| matches!(t.get(i), Level::Wait(w) if w.call == call));
    if let Some(i) = lowest {
        t.truncate(i);
    }
}

/// Rules 1 and 2: the handler `h` (its master record) has returned, and its context's `pc`, `sp` (on `stack`) are these. The answer
/// is the thread's words.
#[allow(clippy::too_many_arguments)]
pub fn handler_returns(
    t: &mut impl Table,
    h: &Handler,
    pc: u64,
    sp: u64,
    stack: Stack,
    own: Stack,
    fault: Fault,
) -> Marks {
    let same = |a: u64, b: u64| pc == a && (sp == b || fault == Fault::PcOnly);
    let taken = || {
        let mut m = h.taken;
        if fault == Fault::DropsHistory {
            m.history = History::default();
        }
        m.history.ran |= h.mark;
        m
    };
    // (what is over this handler is stale)
    if let Some(i) = find(t, h.serial) {
        t.truncate(i);
    }
    let marks = 'to: {
        if same(h.pc, h.sp) {
            break 'to taken();
        }
        // (a live handler's context: a switch to it)
        if fault != Fault::NoSwitch {
            for i in (0..t.len()).rev() {
                let Level::Handler(o) = t.get(i) else {
                    continue;
                };
                if same(o.pc, o.sp) {
                    for j in i + 1..t.len() {
                        if let Level::Wait(w) = t.get(j) {
                            if fault != Fault::DoesNotTell {
                                t.leave(w.call);
                            }
                        }
                    }
                    t.truncate(i);
                    let mut m = o.taken;
                    if fault != Fault::SwitchForgets {
                        m.history.ran |= h.mark | o.mark;
                    }
                    break 'to m;
                }
            }
        }
        if h.in_call != 0 {
            if fault == Fault::KeepsTheWait {
                break 'to taken();
            }
            leave_call(t, h.in_call, fault);
            break 'to Marks::default();
        }
        let near = pc.wrapping_sub(h.pc).wrapping_sub(1) < STEP || fault == Fault::FarStays;
        if h.taken.place.depth > 0 && sp == h.sp && near && fault != Fault::StepLeaves {
            break 'to taken();
        }
        Marks::default()
    };
    // (a wait gone back into runs: it is not under anything)
    if fault != Fault::KeepsReturnedWait {
        if let Some(i) = find(t, marks.place.wait) {
            t.truncate(i);
        }
    }
    // (the code gone to says what is gone, before it can go further down)
    if fault != Fault::PrunesLate {
        prune(t, stack, sp, None, Some(own), fault);
    }
    marks
}

/// A `longjmp` to code at `sp` on `stack` that ran with these words: the levels gone go, and their calls are left.
pub fn jump(
    t: &mut impl Table,
    stack: Stack,
    sp: u64,
    own: Stack,
    marks: Marks,
    fault: Fault,
) -> Marks {
    let leaving = (fault != Fault::JumpDoesNotTell).then_some(own);
    prune(t, stack, sp, leaving, Some(own), fault);
    marks
}

fn waits(t: &impl Table) -> impl Iterator<Item = Wait> + '_ {
    (0..t.len()).filter_map(|i| match t.get(i) {
        Level::Wait(w) => Some(w),
        Level::Handler(_) => None,
    })
}

/// Whether a wait whose frames a cancellation must not skip lies under what runs.
pub fn holds_frames(t: &impl Table) -> bool {
    waits(t).any(|w| w.holds_frames)
}

/// The kept calls' places taken, of those that are counted: the waits on the thread's own stack and the alternate one. (An entry left
/// on a stack of the program's own making may be dead; it must never keep signals from the thread.)
pub fn slots(t: &impl Table, own: Stack, fault: Fault) -> usize {
    waits(t)
        .filter(|w| w.slot && counts(w.stack, own, fault))
        .count()
}

/// Whether a wait on `stack` counts against the kept calls' limit.
pub fn counts(stack: Stack, own: Stack, fault: Fault) -> bool {
    stack == own || stack == Stack::ALTERNATE || fault == Fault::CountsOtherStacks
}

/// The masks that the calls under what runs will put back, together.
pub fn masked(t: &impl Table) -> u64 {
    waits(t).filter_map(|w| w.put_back).fold(0, |a, m| a | m)
}
