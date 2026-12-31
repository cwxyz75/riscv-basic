//! What a thread has on its stacks that a signal handler can leave: one chain of **levels**, the waits and the handlers, and the rules
//! that say what the thread's marks are wherever control goes. The library keeps each record on the stack of the code that makes it
//! and links it here; every mark is put back as a whole value that a level carries, never counted up and down.
//!
//! The rules:
//! 1. **A handler returns to its context** ([`handler_returns`], `same`): the marks are those the context was taken with, and the
//!    chain is what it was then.
//! 2. **A handler returns elsewhere** (not `same`): where it goes is, in this order: a live handler's own context (a switch to an outer
//!    one: that context's state, nothing under it left); else, if the context was taken in a wait, past that wait, which is left for
//!    good; else the context's own state (the code gone to is at that level, and may come back).
//! 3. **A wait says what the thread is whenever its own code runs** ([`wait_runs`]), and finds there whether it was left.
//! 4. **A level below the running stack pointer, on the same stack, is gone** ([`prune`]), and so is one on the alternate stack while
//!    the code is not: the one cure for a jump for good that nothing saw.
//!
//! A `longjmp` is [`jump`]: the waits above where it goes are left.
//!
//! **A handler whose first instruction has not run** (`started` false) is looked through by rule 2: a context taken then was, to the
//! program, taken where that handler's was.

/// No level.
pub const NONE: usize = 0;

/// What the thread's words say of the code that runs.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub struct Marks {
    /// How many library entries the code is inside.
    pub depth: u32,
    /// The library call has had an effect.
    pub effect: u32,
    /// What handlers have run, for the call that is interrupted.
    pub ran: u32,
    /// The cancellation bits that belong to a call (at a point, acting, has moved data).
    pub call: u32,
}

/// Which stack a record or a stack pointer is on. [`Stack::Other`] is one the library cannot tell: nothing on it is ever found gone.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Stack {
    Own,
    Alternate,
    Other,
}

#[derive(Clone, Copy, Debug)]
pub enum Kind {
    Wait {
        /// Frames of the library that a cancellation must not skip are under whatever runs above this wait.
        holds_frames: bool,
        /// A kept call's place is taken.
        slot: bool,
        /// A wait under a mask of its own: the mask it puts back.
        put_back: Option<u64>,
        /// The marks while the wait's own code runs.
        own: Marks,
        /// The marks of the code at the level under, if this wait is left for good.
        before: Marks,
    },
    Handler {
        /// Its first instruction has run.
        started: bool,
        /// The marks when its context was taken.
        taken: Marks,
        /// The context's `pc` and `sp`, which tell it from every other live one.
        pc: u64,
        sp: u64,
    },
}

#[derive(Clone, Copy, Debug)]
pub struct Level {
    pub kind: Kind,
    /// The level this one was linked over ([`NONE`]: none).
    pub under: usize,
    /// Where the record lies.
    pub stack: Stack,
    pub at: u64,
}

/// The records, wherever they are kept. **They must stay readable after the code that made them is gone**: a jump nothing saw leaves
/// records in the chain whose stack has been written over since, so a record cannot live only on the stack it speaks of.
pub trait Chain {
    fn level(&self, id: usize) -> Level;
    /// The wait `id` is left for good: its code must not go on.
    fn leave(&mut self, id: usize);
    /// Rule 4 found `id` gone (`true`), or its code runs after all (`false`). A level gone is passed over by every look.
    fn set_gone(&mut self, id: usize, gone: bool);
    fn gone(&self, id: usize) -> bool;
}

/// Where the thread is after a transfer: the level on top and what its words say.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct State {
    pub top: usize,
    pub marks: Marks,
}

/// A fault planted by the model's test, to see that it is caught. The library passes [`Fault::None`].
#[doc(hidden)]
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Fault {
    None,
    /// A changed `pc` takes the context's marks and level, though it was taken in a wait.
    KeepsTheWait,
    /// The wait is left but not told.
    DoesNotTell,
    /// A handler that has not started is not looked through.
    SeesUnstarted,
    /// Only one unstarted handler is looked through.
    LooksThroughOne,
    /// A switch to an outer context is not recognised.
    NoSwitch,
    /// Contexts are told apart by their `pc` alone.
    PcOnly,
    /// Nothing is found gone by its place on the stack.
    NoPrune,
    /// Levels on the alternate stack stay though the code is off it.
    KeepsAlternate,
    /// Leaving a wait keeps the marks the wait had.
    KeepsOwnMarks,
    /// Of a call's waits, one over another, only the upper is left.
    LeavesOneWait,
    /// A jump does not tell the waits it passes.
    JumpDoesNotTell,
}

/// Rule 4: the code that runs is at `sp` on `stack`. Every level below it on that stack is gone, and, where the code is not on the
/// alternate stack, so is every level on that one (the next signal for it starts at its top). Each level goes by itself: what was
/// linked over a level gone may be live (a record left on the alternate stack lies under a call made since on the thread's own).
pub fn prune(c: &mut impl Chain, top: usize, stack: Stack, sp: u64, fault: Fault) {
    if stack == Stack::Other || fault == Fault::NoPrune {
        return;
    }
    let mut id = top;
    while id != NONE {
        let l = c.level(id);
        let off_alternate =
            stack == Stack::Own && l.stack == Stack::Alternate && fault != Fault::KeepsAlternate;
        if (l.stack == stack && l.at < sp) || off_alternate {
            c.set_gone(id, true);
        }
        id = l.under;
    }
}

/// The level a context taken with `top` on top was, to the program, taken at.
pub fn seen_from(c: &impl Chain, top: usize, fault: Fault) -> usize {
    let mut id = top;
    let mut looked = false;
    while id != NONE {
        let l = c.level(id);
        if !c.gone(id) {
            match l.kind {
                Kind::Handler { started: false, .. }
                    if fault != Fault::SeesUnstarted
                        && !(looked && fault == Fault::LooksThroughOne) =>
                {
                    looked = true
                }
                _ => break,
            }
        }
        id = l.under;
    }
    id
}

/// The waits from `from` down to `to`, which stays, are left.
fn leave_above(c: &mut impl Chain, from: usize, to: usize) {
    let mut id = from;
    while id != NONE && id != to {
        let l = c.level(id);
        if matches!(l.kind, Kind::Wait { .. }) {
            c.leave(id);
        }
        id = l.under;
    }
}

/// Rules 1 and 2: the handler of the level `h` has returned, and its context's `pc` and `sp` are these. `h` need not be linked still
/// (a record that was pruned returns as any does).
pub fn handler_returns(c: &mut impl Chain, h: usize, pc: u64, sp: u64, fault: Fault) -> State {
    let l = c.level(h);
    let Kind::Handler {
        taken,
        pc: was_pc,
        sp: was_sp,
        ..
    } = l.kind
    else {
        unreachable!("a handler's return");
    };
    let same = |a: u64, b: u64| pc == a && (sp == b || fault == Fault::PcOnly);
    let as_taken = State {
        top: l.under,
        marks: taken,
    };
    if same(was_pc, was_sp) {
        return as_taken;
    }
    // (a live handler's context: a switch to it)
    let mut id = l.under;
    while id != NONE && fault != Fault::NoSwitch {
        let o = c.level(id);
        if let Kind::Handler {
            taken,
            pc: a,
            sp: b,
            ..
        } = o.kind
        {
            if same(a, b) && !c.gone(id) {
                if fault != Fault::DoesNotTell {
                    leave_above(c, l.under, o.under);
                }
                return State {
                    top: o.under,
                    marks: taken,
                };
            }
        }
        id = o.under;
    }
    let w = seen_from(c, l.under, fault);
    if w == NONE || fault == Fault::KeepsTheWait {
        return as_taken;
    }
    let mut o = c.level(w);
    if !matches!(o.kind, Kind::Wait { .. }) {
        return as_taken;
    }
    // (waits linked one over another are one call's: it is left whole)
    while o.under != NONE
        && fault != Fault::LeavesOneWait
        && matches!(c.level(o.under).kind, Kind::Wait { .. })
    {
        o = c.level(o.under);
    }
    let Kind::Wait { own, before, .. } = o.kind else {
        unreachable!("the levels of a call's waits");
    };
    if fault != Fault::DoesNotTell {
        leave_above(c, l.under, o.under);
    }
    State {
        top: o.under,
        marks: if fault == Fault::KeepsOwnMarks {
            own
        } else {
            before
        },
    }
}

/// Rule 3: the code of the wait `w` runs, however control came back to it. The answer is what the thread is; the caller first looks
/// whether the wait was left.
pub fn wait_runs(c: &mut impl Chain, w: usize) -> State {
    let Kind::Wait { own, .. } = c.level(w).kind else {
        unreachable!("a wait's code");
    };
    c.set_gone(w, false);
    State { top: w, marks: own }
}

/// A `longjmp` to code that ran with `to` on top and these marks: the waits passed are left. (A chain that does not hold `to`, the
/// jump of a program's own threads between their stacks, leaves nothing.)
pub fn jump(c: &mut impl Chain, top: usize, to: usize, marks: Marks, fault: Fault) -> State {
    let mut id = top;
    while id != NONE && id != to {
        id = c.level(id).under;
    }
    if id == to && fault != Fault::JumpDoesNotTell {
        leave_above(c, top, to);
    }
    State { top: to, marks }
}

/// Whether a wait whose frames a cancellation must not skip lies under what runs.
pub fn holds_frames(c: &impl Chain, top: usize) -> bool {
    walk(c, top).any(|l| {
        matches!(
            l.kind,
            Kind::Wait {
                holds_frames: true,
                ..
            }
        )
    })
}

/// The kept calls' places taken.
pub fn slots(c: &impl Chain, top: usize) -> usize {
    walk(c, top)
        .filter(|l| matches!(l.kind, Kind::Wait { slot: true, .. }))
        .count()
}

/// The mask a context taken with `top` on top says is to be put back: that of the nearest wait under a mask of its own, with no
/// started handler in between.
pub fn put_back(c: &impl Chain, top: usize, fault: Fault) -> Option<u64> {
    for l in walk(c, seen_from(c, top, fault)) {
        match l.kind {
            Kind::Wait {
                put_back: Some(m), ..
            } => return Some(m),
            Kind::Wait { .. } => {}
            Kind::Handler { .. } => break,
        }
    }
    None
}

/// The levels from `top` down that are not gone.
fn walk<'a>(c: &'a impl Chain, top: usize) -> impl Iterator<Item = Level> + 'a {
    let mut id = top;
    core::iter::from_fn(move || {
        while id != NONE {
            let (here, l) = (id, c.level(id));
            id = l.under;
            if !c.gone(here) {
                return Some(l);
            }
        }
        None
    })
}
