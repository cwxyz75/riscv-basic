//! The heal's giving back (`waitcore::giveback`, OD512), over a thread's streams, its records and its place among the walks, against
//! what its calls that are still there hold. Every sequence of events to a depth is run; each planted fault must be caught.
//!
//! The thread runs at a handler level. A call makes a record at its level; a jump nobody saw leaves the records above the level it
//! goes to, which may then be written over, so that reading one of them is a fault. The library heals before it does anything.

use std::collections::HashSet;
use waitcore::giveback::{arrive, heal, owed, Arriving, Fault, Healing, Kind, Said};

/// A fault of the library's own, not of the heal itself.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Slip {
    None,
    Heal(Fault),
    /// A handler's return lets its records go one by one without healing first.
    ReturnDoesNotHeal,
    /// `longjmp` and `pthread_exit` let go of records before they heal.
    LeavesBeforeHealing,
    /// `setjmp` records what has not been healed.
    SetjmpDoesNotHeal,
    /// A closed stream that is still held is on no list.
    HeldUnlisted,
    /// An ending thread leaves the walks' queue only as its records say.
    ExitTrustsRecords,
    /// The library runs a handler without healing first.
    DeliversWithoutHealing,
}

#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug, Default)]
struct Stream {
    held: u32,
    flocked: u32,
    marked: bool,
    closed: bool,
    /// Retired: its record may be another stream's.
    retired: bool,
}

#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
struct Record {
    id: u8,
    kind: u8,
    stream: usize,
    /// A walk's record that put the thread in the queue.
    linked_it: bool,
    level: u8,
    gone: bool,
}

const KINDS: [Kind; 4] = [Kind::Take, Kind::Unlocked, Kind::Input, Kind::Queued];
/// In place of a call's kind: a handler's record, which lies on the same chain and holds nothing.
const HANDLER: u8 = 4;

#[derive(Clone, PartialEq, Eq, Hash, Debug, Default)]
struct Thread {
    level: u8,
    streams: [Stream; 2],
    /// The chain the block names, the oldest first.
    records: Vec<Record>,
    queued: bool,
    /// A `jmp_buf`: the level it was made at and the newest record then.
    jmp: Option<(u8, Option<u8>)>,
    made: u8,
    ended: bool,
    /// The thread was left on a stack of the program's own making, whose records are never found gone.
    hidden: bool,
}

#[derive(Clone, Copy, Debug)]
enum Event {
    /// A stream call that waits for input, or not.
    Call(usize, bool),
    Return,
    Walk(usize),
    Flockfile(usize),
    Funlockfile(usize),
    /// `fclose`, from a handler over a call of the stream.
    Close(usize),
    /// A signal thread's frame arrives, and its handler runs.
    Frame,
    /// The library runs a handler itself, from a byte call that is no entry.
    Delivery,
    HandlerReturns,
    /// A jump nobody saw, to the level.
    Unseen(u8),
    Setjmp,
    Longjmp,
    /// A jump nobody saw to a stack on which nothing is ever found gone: all that follows is the thread's end.
    Hidden,
    /// A library call that changes nothing else, a handler coming at the given step of the heal if handlers are on, which records
    /// nothing and jumps away for good.
    Look(u8),
    /// `pthread_exit`.
    Exit,
    /// The start routine returns, which reads no record.
    Returns,
}

struct Heal<'a> {
    t: &'a mut Thread,
    slip: Slip,
    off: bool,
    /// Steps left before a handler jumps away (if handlers are on).
    cut: u8,
    dead: bool,
}

impl Heal<'_> {
    /// Whether the heal still runs.
    fn step(&mut self) -> bool {
        if !self.off && !self.dead {
            if self.cut == 0 {
                self.dead = true;
            } else {
                self.cut -= 1;
            }
        }
        !self.dead
    }
}

fn said(t: &Thread, stream: usize) -> Said {
    let mut s = Said::default();
    for r in t.records.iter().filter(|r| r.kind != HANDLER) {
        s.record(KINDS[r.kind as usize], r.stream == stream);
    }
    s
}

fn release(t: &mut Thread, s: usize) {
    let f = &mut t.streams[s];
    f.held -= 1;
    if f.held == 0 {
        f.flocked = 0;
        f.retired |= f.closed;
    }
}

impl Healing for Heal<'_> {
    fn handlers_off(&mut self, off: bool) {
        self.off = off;
    }

    fn drop_records(&mut self) {
        if self.step() {
            // (from the newest down, to the first that can be read: one under a live record is never found)
            while self.t.records.last().is_some_and(|r| r.gone) {
                self.t.records.pop();
            }
        }
    }

    fn mend_queue(&mut self, _fault: Fault) {
        if self.step() && !said(self.t, 0).queued {
            self.t.queued = false;
        }
    }

    fn mend_streams(&mut self, fault: Fault) {
        for s in 0..2 {
            loop {
                if !self.step() {
                    return;
                }
                let f = self.t.streams[s];
                if self.slip == Slip::HeldUnlisted && f.closed {
                    break;
                }
                let (held, marked) = owed(f.held, f.flocked, f.marked, said(self.t, s), fault);
                if marked {
                    self.t.streams[s].marked = false;
                }
                if held {
                    release(self.t, s);
                } else {
                    break;
                }
            }
        }
    }
}

/// The arrival of a frame: a record named and not written is one no handler may find.
struct Frame<'a> {
    t: &'a mut Thread,
    slip: Slip,
    off: bool,
    named: bool,
    found: bool,
}

impl Frame<'_> {
    fn look(&mut self) {
        self.found |= self.named && !self.off;
    }
}

impl Arriving for Frame<'_> {
    fn handlers_off(&mut self, off: bool) {
        self.off = off;
        self.look();
    }

    fn heal_and_name(&mut self) {
        self.t.healed(self.slip, u8::MAX);
        self.t.handler_record();
        self.named = true;
        self.look();
    }

    fn mend(&mut self) {
        self.look();
    }

    fn write_record(&mut self) {
        self.named = false;
    }
}

impl Thread {
    /// Whether the newest record is gone, which is all the library sees.
    fn gone(&self) -> bool {
        self.records.last().is_some_and(|r| r.gone)
    }

    fn handler_record(&mut self) {
        self.level += 1;
        self.made += 1;
        self.records.push(Record {
            id: self.made,
            kind: HANDLER,
            stream: 0,
            linked_it: false,
            level: self.level,
            gone: false,
        });
    }

    /// The library's look before it does anything: a heal, if something is gone. `false`: the handler that came in it jumped away.
    fn healed(&mut self, slip: Slip, cut: u8) -> bool {
        if !self.gone() {
            return true;
        }
        let fault = match slip {
            Slip::Heal(f) => f,
            _ => Fault::None,
        };
        let mut h = Heal {
            t: self,
            slip,
            off: false,
            cut,
            dead: false,
        };
        heal(&mut h, fault);
        !h.dead
    }

    /// Let go of the newest record, which the library reads.
    fn pop(&mut self) -> Result<(), String> {
        let r = self.records.pop().unwrap();
        if r.gone {
            return Err("a record that is gone is read".into());
        }
        if r.kind == HANDLER {
            return Ok(());
        }
        match KINDS[r.kind as usize] {
            Kind::Take => release(self, r.stream),
            Kind::Input => self.streams[r.stream].marked = false,
            Kind::Queued if r.linked_it => self.queued = false,
            _ => {}
        }
        Ok(())
    }

    fn push(&mut self, kind: Kind, stream: usize, linked_it: bool) {
        self.made += 1;
        self.records.push(Record {
            id: self.made,
            kind: KINDS.iter().position(|&k| k == kind).unwrap() as u8,
            stream,
            linked_it,
            level: self.level,
            gone: false,
        });
    }

    fn events(&self) -> Vec<Event> {
        let mut e = Vec::new();
        if self.ended {
            return e;
        }
        if self.hidden {
            e.push(Event::Returns);
            return e;
        }
        let here = self
            .records
            .last()
            .filter(|r| !r.gone && r.level == self.level && r.kind != HANDLER)
            .copied();
        for s in 0..2 {
            let f = self.streams[s];
            if !f.closed && !f.retired {
                e.extend([
                    Event::Call(s, false),
                    Event::Call(s, true),
                    Event::Walk(s),
                    Event::Flockfile(s),
                ]);
                if f.held > 0 && self.level > 0 {
                    e.push(Event::Close(s));
                }
            }
            if f.flocked > 0 {
                e.push(Event::Funlockfile(s));
            }
        }
        // (a handler comes while the code at this level waits in a call, or runs on its own)
        if self.level < 2 {
            e.extend([Event::Frame, Event::Delivery]);
        }
        if here.is_some() {
            e.push(Event::Return);
        } else if self.level > 0 {
            e.push(Event::HandlerReturns);
        }
        e.extend((0..self.level).map(Event::Unseen));
        // (`setjmp` is the program's code's, with no call of its level under way)
        if here.is_none() {
            e.push(Event::Setjmp);
        } else if self.level > 0 {
            e.push(Event::Hidden);
        }
        if here.is_none() && self.level == 0 {
            e.push(Event::Returns);
        }
        if self.jmp.is_some() {
            e.push(Event::Longjmp);
        }
        if self.gone() {
            e.extend((0..4).map(Event::Look));
        }
        e.push(Event::Exit);
        e
    }

    fn step(&mut self, event: Event, slip: Slip) -> Result<(), String> {
        let heals = !matches!(
            event,
            Event::Unseen(_)
                | Event::Frame
                | Event::Delivery
                | Event::HandlerReturns
                | Event::Setjmp
                | Event::Hidden
        ) && !(matches!(event, Event::Longjmp | Event::Exit)
            && slip == Slip::LeavesBeforeHealing);
        if heals && !matches!(event, Event::Look(_)) {
            self.healed(slip, u8::MAX);
        }
        match event {
            Event::Call(s, input) => {
                self.streams[s].held += 1;
                self.push(Kind::Take, s, false);
                if input {
                    self.streams[s].marked = true;
                    self.push(Kind::Input, s, false);
                }
            }
            Event::Return => self.pop()?,
            Event::Walk(s) => {
                let first = !self.queued;
                self.queued = true;
                self.push(Kind::Queued, s, first);
            }
            Event::Flockfile(s) => {
                self.streams[s].held += 1;
                self.streams[s].flocked += 1;
            }
            Event::Funlockfile(s) => {
                self.streams[s].flocked -= 1;
                release(self, s);
            }
            Event::Close(s) => {
                let f = &mut self.streams[s];
                f.closed = true;
                // (no call was still under way: the close itself gave back the last take)
                f.retired |= f.held == 0;
            }
            Event::Frame => {
                let mut f = Frame {
                    t: self,
                    slip,
                    off: false,
                    named: false,
                    found: false,
                };
                let fault = match slip {
                    Slip::Heal(f) => f,
                    _ => Fault::None,
                };
                arrive(&mut f, fault);
                if f.found {
                    return Err("a handler finds a record named and not written".into());
                }
            }
            Event::Delivery => {
                if slip != Slip::DeliversWithoutHealing {
                    self.healed(slip, u8::MAX);
                }
                self.handler_record();
            }
            Event::HandlerReturns => {
                // (the handler's end: what it left is gone, and its own frame is about to be)
                if slip == Slip::ReturnDoesNotHeal {
                    while self.records.last().is_some_and(|r| r.level >= self.level) {
                        self.pop()?;
                    }
                } else {
                    self.healed(slip, u8::MAX);
                    // (its own record)
                    self.pop()?;
                }
                self.level -= 1;
            }
            Event::Unseen(to) => {
                for r in &mut self.records {
                    r.gone |= r.level > to || (r.level == to && r.kind != HANDLER);
                }
                self.level = to;
            }
            Event::Setjmp => {
                if slip != Slip::SetjmpDoesNotHeal {
                    self.healed(slip, u8::MAX);
                }
                self.jmp = Some((self.level, self.records.last().map(|r| r.id)));
            }
            Event::Longjmp => {
                let (level, to) = self.jmp.unwrap();
                while self.records.last().is_some_and(|r| Some(r.id) != to) {
                    if self
                        .records
                        .last()
                        .is_some_and(|r| r.level < level && !r.gone)
                    {
                        return Err("a jump lets go of a call that is still under way".into());
                    }
                    self.pop()?;
                }
                self.healed(slip, u8::MAX);
                self.level = level;
            }
            Event::Look(cut) => {
                if !self.healed(slip, cut) {
                    // (the handler jumped to the thread's own code)
                    for r in &mut self.records {
                        r.gone = true;
                    }
                    self.level = 0;
                }
            }
            Event::Hidden => self.hidden = true,
            Event::Returns => {
                if slip != Slip::ExitTrustsRecords {
                    self.queued = false;
                }
                self.ended = true;
            }
            Event::Exit => {
                while !self.records.is_empty() {
                    self.pop()?;
                }
                self.healed(slip, u8::MAX);
                self.ended = true;
            }
        }
        // (a `jmp_buf` of a frame that is left is not to be jumped to)
        // (with a `setjmp` that does not heal, the record it named may be gone already)
        if self.jmp.is_some_and(|(level, to)| {
            level > self.level
                || (slip != Slip::SetjmpDoesNotHeal
                    && to.is_some_and(|id| !self.records.iter().any(|r| r.id == id)))
        }) {
            self.jmp = None;
        }
        self.check(slip)
    }

    /// What holds after the library has looked.
    fn check(&self, slip: Slip) -> Result<(), String> {
        let mut seen = self.clone();
        if seen.hidden {
            return if seen.ended && seen.queued {
                Err("an ended thread is queued".into())
            } else {
                Ok(())
            };
        }
        seen.healed(slip, u8::MAX);
        for (s, f) in seen.streams.iter().enumerate() {
            let said = said(&seen, s);
            if f.held != f.flocked + said.takes {
                return Err(format!("stream {s} held {} times: {f:?}, {said:?}", f.held));
            }
            if f.marked && !said.input {
                return Err(format!("stream {s} stays marked as waited on"));
            }
            if f.closed && f.held == 0 && !f.retired {
                return Err(format!("stream {s} is closed, let go and not retired"));
            }
        }
        if seen.queued != said(&seen, 0).queued {
            return Err(format!("queued as a walk: {}", seen.queued));
        }
        if seen.ended && seen.queued {
            return Err("an ended thread is queued".into());
        }
        Ok(())
    }
}

/// Every sequence of up to `depth` events. `Err`: the first one that fails.
fn run(slip: Slip, depth: usize) -> Result<usize, String> {
    let mut seen = HashSet::new();
    let mut front = vec![(Thread::default(), Vec::new())];
    for _ in 0..depth {
        let mut next = Vec::new();
        for (t, path) in front {
            for e in t.events() {
                let mut to = t.clone();
                let mut path: Vec<Event> = path.clone();
                path.push(e);
                to.step(e, slip).map_err(|m| format!("{m}: {path:?}"))?;
                if seen.insert(to.clone()) {
                    next.push((to, path));
                }
            }
        }
        front = next;
    }
    Ok(seen.len())
}

const DEPTH: usize = 7;

#[test]
fn a_heal_gives_back_what_the_calls_that_are_gone_held() {
    let states = run(Slip::None, DEPTH).unwrap();
    println!("{states} states at depth {DEPTH}");
}

#[test]
fn each_planted_fault_is_caught() {
    for slip in [
        Slip::Heal(Fault::HandlersOn),
        Slip::Heal(Fault::KeepsAll),
        Slip::Heal(Fault::KeepsHold),
        Slip::Heal(Fault::KeepsMark),
        Slip::Heal(Fault::KeepsQueued),
        Slip::Heal(Fault::TakesFlocked),
        Slip::Heal(Fault::OnBeforeWritten),
        Slip::DeliversWithoutHealing,
        Slip::ReturnDoesNotHeal,
        Slip::LeavesBeforeHealing,
        Slip::SetjmpDoesNotHeal,
        Slip::HeldUnlisted,
        Slip::ExitTrustsRecords,
    ] {
        match run(slip, DEPTH) {
            Err(m) => println!("{slip:?}: {m}"),
            Ok(_) => panic!("{slip:?}: not caught"),
        }
    }
}
