//! What a signal handler's run and its ways out do to a thread's signal words. **Nothing is counted and there is no table**: each
//! handler's record (in its frame) and each `jmp_buf` hold whole values, and those are put back.
//!
//! The words are [`Words`]. The records are the [`Handler`]s, each naming the one under it (`saved.top`), so that the thread's chain
//! of them lies on its stacks; a wait's record holds what the words are to be if the call is left.
//!
//! The rules:
//! 1. **A handler returns to its context** (`pc` and `sp` as taken): the words are those the context was taken with, plus the
//!    handler's mark in the call's history, and with the mask its context now says, if the code under it is in a wait that puts
//!    one back.
//! 2. **A handler returns elsewhere** ([`handler_returns`]), in this order: to the context of a handler further down the chain (a
//!    switch: that context's words, with both handlers' marks, and the calls passed are left); else, if the context was taken in a
//!    wait, past that call, which is left for good, with the words its record holds; else, if it was taken inside a library function,
//!    `sp` is unchanged and the new `pc` is at most [`STEP`] bytes ahead, on in that function; else the program's code, with what was
//!    under the context. Where it goes past a call or to the program's code, what is gone below is healed at once, while the records
//!    are all there to read.
//! 3. **A wait that returns** puts back the words it found, but the call's history; its code, however control came to it, first
//!    looks whether the call was left.
//! 4. **A `longjmp`** puts back the words `setjmp` found.
//! 5. **A jump that nobody saw** (the program's own assembly) leaves a handler's words in force. [`heal`], at the start of an
//!    outermost library entry, pops the records below the running stack pointer on
//!    the thread's own stack, and those on the alternate stack while the code is not. A record on the chain that is no longer there
//!    to read was written over: it is gone. The thread's block names two records further down ([`Kept`]), and the heal goes on
//!    from one of them that is still there; with neither, what lay under the lost record is forgotten. The signal thread reads no
//!    record: it knows the innermost one is gone by its address ([`looks`]) and has the thread heal.
//!
//! **A handler whose first instruction has not run** is looked through: a context taken then was, to the program, taken where that
//! handler's was ([`deliver`]).
//!
//! The library's part, which the model takes as given: `started` is a word of the record, written with one store by the handler's
//! own code; a record reached through a pointer is checked (a mark and its serial) before it is believed; and the words are written
//! with the library depth raised.

/// How far ahead a changed `pc` may be for it to be a step over an instruction and not a way out.
pub const STEP: u64 = 16;

/// Where the code that runs is.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub struct Place {
    /// How many library entries the code is inside.
    pub depth: u32,
    /// It is in a cancellation point.
    pub point: bool,
    /// The wait whose code runs (its serial; 0: none).
    pub wait: u64,
    /// The mask that the wait under a mask of its own, whose code runs, puts back.
    pub put_back: Option<u64>,
}

/// What a library call has been through.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub struct History {
    /// What handlers have run.
    pub ran: u32,
    /// The call has had an effect.
    pub effect: u32,
    /// The cancellation bits of the call that are history: acting, has moved data.
    pub cancel: u32,
}

/// What lies under the code that runs, and it with it: the calls it is over.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub struct Under {
    /// Frames of the library are there that a cancellation must not skip.
    pub calling: bool,
    /// Kept calls' places taken (the low 16 bits), and above them which `fork` child's they are: a place is the process's.
    pub slots: u32,
    /// The masks that those calls will put back, together.
    pub masked: u64,
    /// Waits for a time of the real-time clock.
    pub clocks: u32,
    /// The newest record of the locks that the library calls under way hold (the library's: it lets go of those a return leaves).
    pub holds: u64,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub struct Words {
    pub place: Place,
    pub history: History,
    pub under: Under,
    /// The innermost handler's record (its serial; 0: none).
    pub top: u64,
}

#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug, Default)]
pub enum Stack {
    #[default]
    Own,
    Alternate,
    /// Any stack of the program's own making: nothing is ever found gone on it.
    Other,
}

/// A wait's record.
#[derive(Clone, Copy, Debug, Default)]
pub struct Wait {
    /// Unique in the thread (never 0).
    pub serial: u64,
    /// The serial of the outermost wait of the same public call: left together.
    pub call: u64,
    /// The words if the call is left: the program's own code, with what lies under the call.
    pub if_left: Words,
}

/// A handler's record.
#[derive(Clone, Copy, Debug, Default)]
pub struct Handler {
    pub serial: u64,
    /// Its first instruction has run.
    pub started: bool,
    /// What its run adds to the history of a call it interrupted.
    pub mark: u32,
    /// The words when its context was taken.
    pub saved: Words,
    /// The wait the context was taken in (`call` 0: none).
    pub in_call: Wait,
    /// The context's `pc` and `sp`, which tell it from every other live one.
    pub pc: u64,
    pub sp: u64,
    /// The thread's mask when the context was taken (in a wait under a mask of its own, that wait's).
    pub then: u64,
    /// Where the record lies.
    pub stack: Stack,
    pub at: u64,
}

/// What the rules ask of the thread's records.
pub trait Records {
    /// The handler's record `serial`, if it is still to be believed.
    fn handler(&self, serial: u64) -> Option<Handler>;
    /// The call whose outermost wait is `call` is left for good: its code must not go on.
    fn leave(&mut self, call: u64);
    /// What [`Kept`] holds.
    fn kept(&self) -> Kept;
}

/// Two records that the thread's block names beside the innermost, for a heal that finds the innermost written over: the one
/// under it, and the outermost. Neither is believed for being named: a record is read, by its serial, or it is not there.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub struct Kept {
    pub parent: u64,
    pub first: u64,
}

impl Kept {
    /// The handler `h` begins.
    pub fn began(&mut self, h: &Handler) {
        self.parent = h.saved.top;
        if h.saved.top == 0 {
            self.first = h.serial;
        }
    }

    /// The innermost handler is now `top`: a handler has ended, or the program has jumped.
    /// `under` is the record under that one (0: none, or it cannot be read).
    pub fn at(&mut self, top: u64, under: u64) {
        if top == 0 {
            *self = Kept::default();
        } else {
            self.parent = under;
        }
    }
}

/// A fault planted by the model's test, to see that it is caught. The library passes [`Fault::None`].
#[doc(hidden)]
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Fault {
    None,
    /// A value that a return to a context does not put back.
    KeepsDepth,
    KeepsPoint,
    KeepsWait,
    KeepsPutBack,
    KeepsHistory,
    KeepsCalling,
    KeepsSlots,
    KeepsMasked,
    KeepsClocks,
    KeepsTop,
    /// A changed `pc` goes on in the wait its context was taken in.
    StaysInTheWait,
    /// The call is left but not told.
    DoesNotTell,
    /// A handler that has not started is not looked through.
    SeesUnstarted,
    /// ... or is looked through though a wait made over it runs.
    MissesWaitOverUnstarted,
    /// A switch to an outer context is not recognised.
    NoSwitch,
    /// Contexts are told apart by their `pc` alone.
    PcOnly,
    /// A switch to an outer context forgets the handlers' marks.
    SwitchForgets,
    /// A step over an instruction inside a library function leaves the function.
    StepLeaves,
    /// Any changed `pc` with `sp` unchanged stays in the library function.
    FarStays,
    /// Nothing is healed.
    NoHeal,
    /// Records on the alternate stack stay though the code is off it.
    KeepsAlternate,
    /// Records on a stack of the program's own making are healed by their address alone.
    HealsAnyStack,
    /// A handler's run adds nothing to the history.
    NoMark,
    /// A wait that returns leaves what it added under the code.
    WaitForgets,
    /// A handler's change to the mask a wait puts back is lost: as it returns, or as a wait inside that call does.
    LosesEdit,
    /// What a changed `pc` leaves behind is healed only later.
    HealsLate,
    /// A record that was written over stops the healing.
    KeepsUnread,
    /// The records that the block names are not looked for.
    LosesChain,
    /// The signal thread does not see that the innermost record is gone.
    NeverLooks,
    /// A switch to a context taken in a wait under a mask of its own goes on under the mask of the handler that switched.
    WrongWaitMask,
    /// A `fork` child is given back the parked calls that its parent's records count.
    PutsBackParentsSlots,
    /// A frame's record is not named as the one under the innermost.
    NeverNamed,
}

/// The words of the program's code that runs over the chain `top`: what the innermost handler began with. (A wait's `if_left`.)
pub fn program(records: &impl Records, top: u64) -> Words {
    over(records.handler(top).map(|h| h.saved), top)
}

/// [`program`], told the words that the handler `top` was made over (`None`: no record).
pub fn over(saved: Option<Words>, top: u64) -> Words {
    let under = saved.map_or_else(Under::default, |w| {
        let mut u = w.under;
        u.calling |= w.place.depth > 0;
        u
    });
    Words {
        under,
        top,
        ..Words::default()
    }
}

/// Rule 3: a wait that found the words `before` returns.
pub fn wait_returns(now: &mut Words, before: Words, fault: Fault) {
    let (history, put_back) = (now.history, now.place.put_back);
    if fault != Fault::WaitForgets {
        put_back_all(now, before, fault);
        now.history = history;
        // (a wait inside one that puts a mask back: what a handler said of that mask stands)
        if before.place.put_back.is_some() && fault != Fault::LosesEdit {
            now.place.put_back = put_back;
        }
    }
}

/// Rule 4: `setjmp` found the words `saved`.
pub fn jump(now: &mut Words, saved: Words, fault: Fault) {
    put_back_all(now, saved, fault);
}

/// The places taken that a return to words saying `saved` puts in force where the block says `now`: none of a parent's are given
/// back to a `fork` child.
pub fn places(saved: u32, now: u32) -> u32 {
    if saved >> 16 == now >> 16 {
        saved
    } else {
        now & !0xffff
    }
}

/// Put back `from`, a whole set of words.
fn put_back_all(now: &mut Words, from: Words, fault: Fault) {
    let kept = *now;
    *now = from;
    if fault != Fault::PutsBackParentsSlots {
        now.under.slots = places(from.under.slots, kept.under.slots);
    }
    match fault {
        Fault::KeepsDepth => now.place.depth = kept.place.depth,
        Fault::KeepsPoint => now.place.point = kept.place.point,
        Fault::KeepsWait => now.place.wait = kept.place.wait,
        Fault::KeepsPutBack => now.place.put_back = kept.place.put_back,
        Fault::KeepsHistory => now.history = kept.history,
        Fault::KeepsCalling => now.under.calling = kept.under.calling,
        Fault::KeepsSlots => now.under.slots = kept.under.slots,
        Fault::KeepsMasked => now.under.masked = kept.under.masked,
        Fault::KeepsClocks => now.under.clocks = kept.under.clocks,
        Fault::KeepsTop => now.top = kept.top,
        _ => {}
    }
}

/// A handler is to run over the code whose words are `now`; `wait` is the record of the wait `now.place.wait` names. `new` has its
/// `serial`, `mark`, `pc`, `sp`, `stack` and `at`. The answer is its record; `now` is the words the handler starts with.
pub fn deliver(
    records: &impl Records,
    now: &mut Words,
    wait: Option<Wait>,
    mut new: Handler,
    fault: Fault,
) -> Handler {
    let unstarted = records
        .handler(now.top)
        .filter(|h| !h.started && fault != Fault::SeesUnstarted);
    let current = wait.filter(|w| w.serial == now.place.wait);
    new.in_call = match unstarted {
        Some(h) if h.in_call.call != 0 => h.in_call,
        Some(_) if fault == Fault::MissesWaitOverUnstarted => Wait::default(),
        _ => current.unwrap_or_default(),
    };
    new.started = false;
    new.saved = *now;
    // (the handler is the program's code, over what was under the context)
    now.place = Place::default();
    now.history = History::default();
    // (inside a library function, its frames are under the handler)
    now.under.calling |= new.saved.place.depth > 0;
    now.top = new.serial;
    new
}

/// Rule 1: a handler whose context still says where it was taken, or a step on from there inside a library function, returns: the
/// words `saved`, with what its run adds (`mark`), and the mask the context says where it is the one a wait puts back. The second
/// answer is the mask the thread goes on with: `then` in that wait, the context's anywhere else.
pub fn resumes(saved: Words, mark: u32, then: u64, mask: u64, fault: Fault) -> (Words, u64) {
    let mut w = saved;
    if fault != Fault::NoMark {
        w.history.ran |= mark;
    }
    if w.place.put_back.is_some() && fault != Fault::LosesEdit {
        w.place.put_back = Some(mask);
    }
    (
        w,
        if w.place.put_back.is_some() {
            then
        } else {
            mask
        },
    )
}

/// Rules 1 and 2: the handler `h` has returned, and its context's `pc`, `sp` (on `stack`) and `mask` are these. The answer is
/// the mask the thread goes on with.
#[allow(clippy::too_many_arguments)]
pub fn handler_returns(
    records: &mut impl Records,
    now: &mut Words,
    h: &Handler,
    pc: u64,
    sp: u64,
    stack: Stack,
    mask: u64,
    fault: Fault,
) -> u64 {
    let same = |a: u64, b: u64| pc == a && (sp == b || fault == Fault::PcOnly);
    let taken = || resumes(h.saved, h.mark, h.then, mask, fault);
    // (the context's mask is the thread's from here, or the one that the wait it is in puts back, the thread keeping the wait's)
    let under_wait = |w: &Words, then: u64| {
        if w.place.put_back.is_some() {
            then
        } else {
            mask
        }
    };
    if same(h.pc, h.sp) {
        let (w, then) = taken();
        put_back_all(now, w, fault);
        return then;
    }
    // (the context of a handler further down: a switch to it, past the calls of those between)
    let mut below = h.saved.top;
    let mut steps = 0;
    while let Some(o) = records.handler(below).filter(|_| fault != Fault::NoSwitch) {
        if same(o.pc, o.sp) {
            let mut r = Some(*h);
            while let Some(x) = r.filter(|x| x.serial != o.serial) {
                let call = x.in_call.call;
                if call != 0 && call != o.in_call.call && fault != Fault::DoesNotTell {
                    records.leave(call);
                }
                r = records.handler(x.saved.top);
            }
            let mut w = o.saved;
            if fault != Fault::SwitchForgets {
                w.history.ran |= h.mark | o.mark;
            }
            if w.place.put_back.is_some() && fault != Fault::LosesEdit {
                w.place.put_back = Some(mask);
            }
            put_back_all(now, w, fault);
            let then = if fault == Fault::WrongWaitMask {
                h.then
            } else {
                o.then
            };
            return under_wait(&w, then);
        }
        below = o.saved.top;
        steps += 1;
        if steps > 64 {
            break;
        }
    }
    if h.in_call.call != 0 {
        if fault == Fault::StaysInTheWait {
            put_back_all(now, taken().0, fault);
            return mask;
        }
        if fault != Fault::DoesNotTell {
            records.leave(h.in_call.call);
        }
        put_back_all(now, h.in_call.if_left, fault);
        if fault != Fault::HealsLate {
            heal(records, now, stack, sp, fault);
        }
        return mask;
    }
    let near = pc.wrapping_sub(h.pc).wrapping_sub(1) < STEP || fault == Fault::FarStays;
    if h.saved.place.depth > 0 && sp == h.sp && near && fault != Fault::StepLeaves {
        let (w, then) = taken();
        put_back_all(now, w, fault);
        return then;
    }
    // (the program's code: what was under the context stays)
    let mut w = h.saved;
    w.place = Place::default();
    w.history = History::default();
    // (a library function left for good gives up what it had put under the code)
    if h.saved.place.depth > 0 {
        w.under = program(records, h.saved.top).under;
    }
    put_back_all(now, w, fault);
    if fault != Fault::HealsLate {
        heal(records, now, stack, sp, fault);
    }
    mask
}

/// Whether what lies at `at` on `on` is gone while the code runs at `sp` on `stack`.
pub fn gone(at: u64, on: Stack, stack: Stack, sp: u64, fault: Fault) -> bool {
    let below = on == stack && at < sp && (stack != Stack::Other || fault == Fault::HealsAnyStack);
    let off = on == Stack::Alternate && stack != Stack::Alternate && fault != Fault::KeepsAlternate;
    below || off
}

/// What the signal thread can tell without reading a record: the innermost one, at `at` on `on`, is gone while the thread runs at
/// `sp` on `stack`, and the thread must heal before its words are acted on.
pub fn looks(now: &Words, at: u64, on: Stack, stack: Stack, sp: u64, fault: Fault) -> bool {
    now.top != 0 && fault != Fault::NeverLooks && gone(at, on, stack, sp, fault)
}

/// Rule 5: the program's code runs at `sp` on `stack`. (The library calls it at an outermost entry only: the signal thread reads no
/// thread's stack.)
pub fn heal(records: &impl Records, now: &mut Words, stack: Stack, sp: u64, fault: Fault) {
    if fault == Fault::NoHeal {
        return;
    }
    // (each of the two is gone on from once at most: one of them may lie above the record that is written over, and lead back)
    let kept = records.kept();
    let mut further = [kept.parent, kept.first];
    while now.top != 0 {
        let Some(h) = records.handler(now.top) else {
            if fault == Fault::KeepsUnread {
                break;
            }
            let next = further.iter_mut().find(|id| {
                **id != 0
                    && **id != now.top
                    && fault != Fault::LosesChain
                    && records.handler(**id).is_some()
            });
            match next.map(core::mem::take) {
                // (what the program's code runs over, over that record)
                Some(id) => {
                    let w = program(records, id);
                    let slots = now.under.slots;
                    (now.under, now.top) = (w.under, w.top);
                    now.under.slots = places(w.under.slots, slots);
                    continue;
                }
                None => {
                    let slots = places(0, now.under.slots);
                    now.under = Under {
                        slots,
                        ..Under::default()
                    };
                    now.top = 0;
                    break;
                }
            }
        };
        if !gone(h.at, h.stack, stack, sp, fault) {
            break;
        }
        // (program code runs over a wait only under one of its handlers: with this one gone, the wait it was over is gone too,
        // wherever the code has gone down to since)
        let under = if h.in_call.call != 0 {
            h.in_call.if_left
        } else {
            let mut w = h.saved;
            if h.saved.place.depth > 0 {
                w.under = program(records, h.saved.top).under;
            }
            w
        };
        let slots = now.under.slots;
        now.under = under.under;
        if fault != Fault::PutsBackParentsSlots {
            now.under.slots = places(under.under.slots, slots);
        }
        now.top = under.top;
    }
}
