//! The thread's tables (`waitcore::table`, OD513) against what is really live. Every sequence of events to a depth is run, over
//! three stacks, with no memory contents at all: the tables are in the block and only addresses are compared. Checked after every
//! event:
//! - a stream that a live call holds is never let go;
//! - a wait or a handler that is live keeps its entry;
//! - what differs from the truth only forgets or keeps a stream held: a stream is let go by a seen exit alone;
//! - a seen exit leaves no entry, and no stream held, of what it leaves (but a stream whose entry was inferred gone before);
//! - a returning handler finds its own entry, or none if it made none.
//!
//! Each planted fault must be caught.

use std::collections::HashSet;
use waitcore::levels::Stack;
use waitcore::table::{walk_passes, Fault, Key, Table, Tables, CAP};

/// A fault of the library's, not of the table's rules.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Slip {
    None,
    Table(Fault),
    /// A delivery that makes no entry drops nothing either.
    PlainDeliveryKeeps,
    /// The library runs a handler itself and drops nothing first.
    DeliveryKeeps,
    /// What is inferred dead is let go.
    InferenceReleases,
    /// A thread's end lets go of what its entries name alone, not of what its streams say it owns.
    EndByEntries,
}

const BASE: [u64; 3] = [1000, 2000, 3000];
/// The size of a frame of the library's: two records of streams lie in it, at its two lowest addresses.
const FRAME: u64 = 4;

/// Which stack a place is on: the three are a thousand apart (the frames go down from each base).
fn class(at: u64) -> Stack {
    match at.div_ceil(1000) {
        1 => Stack::Own,
        2 => Stack::Alternate,
        _ => Stack::Other,
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
enum What {
    /// A stream call that holds `takes` streams.
    Call(u8),
    /// A wait, and whether the words name it: not yet as it begins, and no more as it ends.
    Wait(bool),
    /// A handler, and whether it made an entry.
    Handler(bool),
}

#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
struct Frame {
    what: What,
    /// The frame's own number, its entries' ids being `id * 2` and `id * 2 + 1`.
    id: u64,
    /// Where the code under it stood.
    stack: Stack,
    sp: u64,
    /// A handler's: where its frame lies, from where it returns.
    frame: (Stack, u64),
}

#[derive(Clone, PartialEq, Eq, Hash, Debug)]
struct World {
    /// The entries, as the library has them: a hold's value is its take's number, a handler's the newest hold at its delivery.
    table: Tables<u64, u64, u64>,
    /// The streams held, by take.
    held: Vec<u64>,
    live: Vec<Frame>,
    stack: Stack,
    sp: u64,
    made: u64,
    /// A `jmp_buf`: how many frames were live, where, and the newest handler and hold then.
    jmp: Option<(usize, Stack, u64, u64, u64)>,
    /// A stream was let go where no exit was seen.
    let_go: bool,
    /// The library's word that there may be something to look for.
    any_entry: bool,
}

impl Default for World {
    fn default() -> Self {
        World {
            table: Tables::default(),
            held: Vec::new(),
            live: Vec::new(),
            stack: Stack::Own,
            sp: BASE[0],
            made: 0,
            jmp: None,
            let_go: false,
            any_entry: false,
        }
    }
}

#[derive(Clone, Copy, Debug)]
enum Event {
    /// A stream call that holds one or two streams.
    Call(u8),
    Wait,
    /// The wait's code stores, or puts back, what the words name.
    Name,
    Return,
    /// A signal: by a frame of the signal thread's or by the library itself, on the alternate stack or not.
    Signal {
        own: bool,
        alternate: bool,
    },
    HandlerReturns,
    /// A jump nobody saw, to where the code with this many frames under it stood.
    Unseen(usize),
    Setjmp,
    Longjmp,
    /// The program's code calls further down.
    Deeper,
    /// The program's code goes on on a stack of its own making.
    Elsewhere,
    /// The thread ends (`pthread_exit`, a cancellation, `exit`, a return): its streams say which it owns.
    End,
}

impl World {
    fn fault(slip: Slip) -> Fault {
        match slip {
            Slip::Table(f) => f,
            _ => Fault::None,
        }
    }

    /// Whether the words name no wait and no call: the program's own code, a handler's among it.
    fn outermost(&self) -> bool {
        self.live
            .iter()
            .all(|f| matches!(f.what, What::Handler(_) | What::Wait(false)))
    }

    /// `Tables::prune`, as the library calls it: the pushing code stands at `sp`.
    fn prune(&mut self, sp: u64, at: u64, outermost: bool, slip: Slip) {
        let stack = self.stack;
        let before = self.table;
        self.table
            .prune(class, stack, sp, at, outermost, Self::fault(slip));
        if self.table.nothing_to_look_for(Self::fault(slip)) {
            self.any_entry = false;
        }
        if slip == Slip::InferenceReleases {
            for i in 0..before.holds.len() {
                let (id, _, take) = before.holds.entry(i).unwrap();
                if self.table.holds.get(id).is_none() {
                    let n = self.held.len();
                    self.held.retain(|&t| t != take);
                    self.let_go |= self.held.len() != n;
                }
            }
        }
    }

    /// A seen exit's releases: the holds made since `upto` was the newest.
    fn release(&mut self, to: u64, upto: u64, slip: Slip) {
        while let Some((id, take)) = self.table.release(to, upto, Self::fault(slip)) {
            self.held.retain(|&t| t != take);
            self.table.holds.remove(id);
            if slip == Slip::Table(Fault::CutsOnlyItself) {
                break;
            }
        }
    }

    fn events(&self) -> Vec<Event> {
        let mut e = Vec::new();
        // (the code that runs is the innermost frame's: a handler's or the program's calls out; a call's waits or is signalled)
        let top = self.live.last().map(|f| f.what);
        let program = matches!(top, None | Some(What::Handler(_)));
        if program {
            e.extend([Event::Call(1), Event::Call(2), Event::Deeper, Event::Setjmp]);
            if self.jmp.is_some() {
                e.push(Event::Longjmp);
            }
            if self.stack == Stack::Own {
                e.push(Event::Elsewhere);
            }
        }
        if !matches!(top, Some(What::Wait(_))) {
            e.push(Event::Wait);
        }
        for own in [false, true] {
            for alternate in [false, true] {
                e.push(Event::Signal { own, alternate });
            }
        }
        match top {
            Some(What::Call(_)) => e.push(Event::Return),
            Some(What::Wait(named)) => {
                e.push(Event::Name);
                // (a wait ends when the words name it no more)
                if !named {
                    e.push(Event::Return);
                }
            }
            Some(What::Handler(_)) => e.push(Event::HandlerReturns),
            None => {}
        }
        // (the program's code cannot leave a call that it is inside: a jump out of one is a handler's)
        if matches!(self.live.last().map(|f| f.what), Some(What::Handler(_))) {
            e.extend((0..self.live.len()).map(Event::Unseen));
        }
        e.push(Event::End);
        e
    }

    /// Where the code with `n` frames under it stands.
    fn leave_to(&mut self, n: usize) -> Vec<Frame> {
        let left = self.live.split_off(n);
        (self.stack, self.sp) = (left[0].stack, left[0].sp);
        left
    }

    /// `false`: there was no room, so nothing happened.
    fn step(&mut self, event: Event, slip: Slip) -> Result<bool, String> {
        match event {
            Event::Call(_) | Event::Wait => {
                let program = self.outermost();
                // (a stream call is an entry of the library's, and the program's code calls in by it: an outermost look first,
                // if the word says there may be something; a wait's look is its own)
                if program && matches!(event, Event::Call(_)) && self.any_entry {
                    let sp = self.sp;
                    self.prune(sp, u64::MAX, true, slip);
                }
                self.made += 1;
                let id = self.made;
                let n = match event {
                    Event::Call(n) => n,
                    _ => 1,
                };
                let (stack, under) = (self.stack, self.sp);
                let sp = under - FRAME;
                self.sp = sp;
                for k in 0..u64::from(n) {
                    if matches!(event, Event::Call(_)) {
                        self.table
                            .prune_for_hold(class, stack, sp, sp + k, Self::fault(slip));
                    } else {
                        self.any_entry = true;
                        let (at, fault) = (sp + k, Self::fault(slip));
                        self.table
                            .prune_for_wait(class, stack, sp, at, program, fault);
                        let stale = |i| self.table.handlers.entry(i).unwrap();
                        if let Some((id, _, _)) =
                            (0..self.table.handlers.len())
                                .map(stale)
                                .find(|&(_, k, _)| {
                                    program
                                        && class(k.at) == stack
                                        && stack != Stack::Other
                                        && k.at < sp
                                })
                        {
                            return Err(format!("a wait keeps the dead handler {id}"));
                        }
                    }
                    let (eid, key) = (
                        id * 2 + k,
                        Key {
                            at: sp + k,
                            pinned: false,
                        },
                    );
                    let went = if matches!(event, Event::Call(_)) {
                        self.held.push(eid);
                        self.table.holds.push(eid, key, eid)
                    } else {
                        self.table.waits.push(eid, key, eid)
                    };
                    if !went {
                        return Ok(false);
                    }
                }
                let what = match event {
                    Event::Call(n) => What::Call(n),
                    _ => What::Wait(false),
                };
                self.live.push(Frame {
                    what,
                    id,
                    stack,
                    sp: under,
                    frame: (stack, sp),
                });
            }
            Event::Name => {
                if let Some(Frame {
                    what: What::Wait(named),
                    ..
                }) = self.live.last_mut()
                {
                    *named = !*named;
                }
            }
            Event::Return => {
                let f = *self.live.last().unwrap();
                self.live.pop();
                (self.stack, self.sp) = (f.stack, f.sp);
                for k in (0..2).rev() {
                    let id = f.id * 2 + k;
                    if let Some(take) = self.table.holds.get(id) {
                        self.held.retain(|&t| t != take);
                        self.table.holds.remove(id);
                    }
                    self.table.waits.remove(id);
                }
            }
            Event::Signal { own, alternate } => {
                self.made += 1;
                let id = self.made;
                let (stack, under) = (self.stack, self.sp);
                let (to, at) = if alternate && stack != Stack::Alternate {
                    (Stack::Alternate, BASE[1] - FRAME)
                } else {
                    (stack, under - FRAME)
                };
                // (sparse: an entry only if something of the library's lies under the context, as its words say)
                let plain = self.outermost();
                let skip =
                    plain && slip == Slip::PlainDeliveryKeeps || own && slip == Slip::DeliveryKeeps;
                if !skip {
                    self.prune(under, at, plain, slip);
                }
                self.any_entry |= !plain;
                let holds = self.table.holds.newest();
                if !plain
                    && !self
                        .table
                        .handlers
                        .push(id * 2, Key { at, pinned: false }, holds)
                {
                    return Ok(false);
                }
                // (the handler's starting words are written)
                let top = self.table.handlers.newest();
                self.table.back_to(top, 0, Self::fault(slip));
                (self.stack, self.sp) = (to, at);
                self.live.push(Frame {
                    what: What::Handler(!plain),
                    id,
                    stack,
                    sp: under,
                    frame: (to, at),
                });
            }
            Event::HandlerReturns => {
                let f = *self.live.last().unwrap();
                let (stack, at) = f.frame;
                (self.stack, self.sp) = (stack, at);
                let What::Handler(entered) = f.what else {
                    unreachable!()
                };
                match self.table.handlers.at(at) {
                    Some((id, holds)) if entered && id == f.id * 2 => {
                        // (back to where it was taken: nothing made since its delivery is its to let go)
                        self.release(holds, holds, slip);
                        self.table.back_to(id - 1, 0, Self::fault(slip));
                    }
                    None if !entered => {}
                    found => {
                        return Err(format!("the handler {} finds {found:?}", f.id));
                    }
                }
                self.live.pop();
                (self.stack, self.sp) = (f.stack, f.sp);
            }
            Event::Unseen(n) => {
                self.leave_to(n);
            }
            Event::Setjmp => {
                self.jmp = Some((
                    self.live.len(),
                    self.stack,
                    self.sp,
                    self.table.handlers.newest(),
                    self.table.holds.newest(),
                ));
            }
            Event::Longjmp => {
                let (n, stack, sp, top, holds) = self.jmp.unwrap();
                let left: Vec<Frame> = self.live.split_off(n);
                (self.stack, self.sp) = (stack, sp);
                let newest = self.table.handlers.newest();
                let upto = self.table.handlers.get(newest).unwrap_or(0);
                self.release(holds, upto, slip);
                self.table
                    .jumped(class, stack, sp, top, 0, Self::fault(slip));
                self.table.back_to(top, 0, Self::fault(slip));
                for f in left {
                    for k in 0..2 {
                        let id = f.id * 2 + k;
                        if self.table.handlers.get(id).is_some()
                            || self.table.waits.get(id).is_some()
                            || self.table.holds.get(id).is_some() && id <= upto
                        {
                            return Err(format!("siglongjmp leaves the entry {id}"));
                        }
                    }
                }
            }
            Event::Deeper => self.sp -= FRAME,
            Event::Elsewhere => (self.stack, self.sp) = (Stack::Other, BASE[2]),
            Event::End => {
                if slip == Slip::EndByEntries {
                    self.release(0, u64::MAX, slip);
                } else {
                    self.held.clear();
                }
                if !self.held.is_empty() {
                    return Err(format!("an ended thread owns {:?}", self.held));
                }
                *self = World::default();
                return Ok(true);
            }
        }
        // (a `jmp_buf` of a frame that is left is not jumped to)
        if self.jmp.is_some_and(|(n, stack, sp, _, id)| {
            n > self.live.len()
                || n.checked_sub(1).map_or(0, |i| self.live[i].id) != id
                || n == self.live.len() && (stack != self.stack || sp < self.sp)
        }) {
            self.jmp = None;
        }
        self.check()?;
        Ok(true)
    }

    fn check(&self) -> Result<(), String> {
        if self.let_go {
            return Err("a stream is let go where no exit was seen".into());
        }
        for f in &self.live {
            for k in 0..2 {
                let id = f.id * 2 + k;
                let has = match f.what {
                    What::Call(n) if k < u64::from(n) => {
                        if !self.held.contains(&id) {
                            return Err(format!("the live call {}'s stream is let go", f.id));
                        }
                        self.table.holds.get(id).is_some()
                    }
                    What::Wait(_) if k == 0 => self.table.waits.get(id).is_some(),
                    What::Handler(true) if k == 0 => self.table.handlers.get(id).is_some(),
                    _ => true,
                };
                if !has {
                    return Err(format!("the live {:?} {} has no entry", f.what, f.id));
                }
            }
        }
        // (dead entries of streams do not pile up in one place, and one that a look has yet to find brings the look about)
        let holds = self.table.holds;
        for i in 0..holds.len() {
            let (_, key, take) = holds.entry(i).unwrap();
            if (0..i).any(|j| holds.entry(j).unwrap().1.at == key.at) {
                return Err(format!("two streams' entries in one place, {}", key.at));
            }
            let live = self.live.iter().any(|f| take / 2 == f.id);
            if !live && !self.any_entry {
                return Err(format!(
                    "the dead stream entry {take} is looked for no more"
                ));
            }
        }
        // (what is dead by place or by stack does not stay past the next outermost look)
        let mut next = self.table;
        next.prune(class, self.stack, self.sp, u64::MAX, true, Fault::None);
        let below = |(id, k, _): (u64, Key, u64)| {
            (class(k.at) == self.stack && class(k.at) != Stack::Other && k.at < self.sp)
                .then_some(id)
        };
        for t in [next.handlers, next.waits, next.holds] {
            if let Some(id) = (0..t.len()).find_map(|i| below(t.entry(i).unwrap())) {
                return Err(format!("the entry {id} below the code stays"));
            }
        }
        Ok(())
    }
}

/// Every sequence of up to `depth` events. `Err`: the first one that fails.
fn run(slip: Slip, depth: usize) -> Result<usize, String> {
    let mut seen = HashSet::new();
    let mut front = vec![(World::default(), Vec::new())];
    for _ in 0..depth {
        let mut next = Vec::new();
        for (w, path) in front {
            for e in w.events() {
                let mut to = w.clone();
                let mut path: Vec<Event> = path.clone();
                path.push(e);
                let went = to.step(e, slip).map_err(|m| format!("{m}: {path:?}"))?;
                if went && seen.insert(to.clone()) {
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
fn the_tables_only_forget_or_keep_held() {
    let states = run(Slip::None, DEPTH).unwrap();
    println!("{states} states at depth {DEPTH}");
}

#[test]
fn each_planted_fault_is_caught() {
    for slip in [
        Slip::Table(Fault::NeverPrunes),
        Slip::Table(Fault::PrunesAbove),
        Slip::Table(Fault::PrunesOwnFrame),
        Slip::Table(Fault::KeepsSamePlace),
        Slip::Table(Fault::CutsOnlyItself),
        Slip::PlainDeliveryKeeps,
        Slip::DeliveryKeeps,
        Slip::InferenceReleases,
        Slip::EndByEntries,
        Slip::Table(Fault::PrunesAtEntry),
        Slip::Table(Fault::WriteCutsWaits),
        Slip::Table(Fault::WaitKeeps),
        Slip::Table(Fault::HoldsLookWhenFull),
        Slip::Table(Fault::ForgetsHolds),
    ] {
        match run(slip, DEPTH) {
            Err(m) => println!("{slip:?}: {m}"),
            Ok(_) => panic!("{slip:?}: not caught"),
        }
    }
}

/// Two of the program's own threads, switched out of handlers over stream calls and resumed first-in first-out: the first
/// one's return lets go of nothing of the second's.
#[test]
fn a_return_lets_go_of_nothing_made_since() {
    for fault in [Fault::None, Fault::ReleasesNewer] {
        let mut t: Tables<u64, u64, u64> = Tables::default();
        let key = |at| Key { at, pinned: false };
        // (A's take, its handler; B's take on a stack of the program's, its handler, which switches back)
        assert!(t.holds.push(1, key(990), 1));
        assert!(t.handlers.push(2, key(900), 1));
        assert!(t.holds.push(3, key(2990), 3));
        assert!(t.handlers.push(4, key(2900), 3));
        // (A's handler returns to its context: to the words of its delivery)
        let let_go = t.release(1, 1, fault);
        assert_eq!(let_go.is_some(), fault == Fault::ReleasesNewer);
    }
}

/// A full table takes no more and keeps what it has.
#[test]
fn a_full_table_refuses() {
    let mut t: Table<u64> = Table::default();
    let key = |at| Key { at, pinned: false };
    for i in 0..CAP as u64 {
        assert!(t.push(i + 1, key(100 - i), i));
    }
    assert!(!t.push(99, key(1), 0));
    assert_eq!(t.len(), CAP);
    // (a push that stands above them all makes room)
    t.prune(|_| Stack::Own, Stack::Own, 200, 196, Fault::None);
    assert!(t.is_empty());
}

/// A walk passes a marked stream only if that drops nothing.
#[test]
fn a_left_mark_drops_no_output() {
    for marked in [false, true] {
        for buffered in [false, true] {
            for failed in [false, true] {
                if walk_passes(marked, buffered, failed) {
                    assert!(marked && (!buffered || failed));
                }
            }
        }
    }
    assert!(walk_passes(true, false, false));
    assert!(!walk_passes(true, true, false));
}
