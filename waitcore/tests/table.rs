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
use waitcore::table::{walk_passes, Fault, Key, Table, CAP};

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

#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
enum What {
    /// A stream call that holds `takes` streams.
    Call(u8),
    /// A wait.
    Wait,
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
    /// The entries: a hold's value is its take's number, others' the frame's.
    table: Table<u64>,
    /// The streams held, by take.
    held: Vec<u64>,
    live: Vec<Frame>,
    stack: Stack,
    sp: u64,
    made: u64,
    /// A `jmp_buf`: how many frames were live, where, and the newest entry then.
    jmp: Option<(usize, Stack, u64, u64, u64)>,
    /// A stream was let go where no exit was seen.
    let_go: bool,
}

impl Default for World {
    fn default() -> Self {
        World {
            table: Table::default(),
            held: Vec::new(),
            live: Vec::new(),
            stack: Stack::Own,
            sp: BASE[0],
            made: 0,
            jmp: None,
            let_go: false,
        }
    }
}

#[derive(Clone, Copy, Debug)]
enum Event {
    /// A stream call that holds one or two streams.
    Call(u8),
    Wait,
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

    fn prune(&mut self, at: u64, slip: Slip) {
        let (stack, sp) = (self.stack, self.sp);
        let before = self.table;
        self.table.prune(stack, sp, at, Self::fault(slip));
        if slip == Slip::InferenceReleases {
            for i in 0..before.len() {
                let (id, _, take) = before.entry(i).unwrap();
                if self.table.get(id).is_none() {
                    let n = self.held.len();
                    self.held.retain(|&t| t != take);
                    self.let_go |= self.held.len() != n;
                }
            }
        }
    }

    fn push(&mut self, id: u64, stack: Stack, at: u64, val: u64) -> bool {
        let key = Key {
            stack,
            at,
            pinned: false,
        };
        self.table.push(id, key, val)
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
        if !matches!(top, Some(What::Wait)) {
            e.push(Event::Wait);
        }
        for own in [false, true] {
            for alternate in [false, true] {
                e.push(Event::Signal { own, alternate });
            }
        }
        match top {
            Some(What::Call(_) | What::Wait) => e.push(Event::Return),
            Some(What::Handler(_)) => e.push(Event::HandlerReturns),
            None => {}
        }
        e.extend((0..self.live.len()).map(Event::Unseen));
        e.push(Event::End);
        e
    }

    /// Where the code with `n` frames under it stands.
    fn leave_to(&mut self, n: usize) -> Vec<Frame> {
        let left = self.live.split_off(n);
        (self.stack, self.sp) = (left[0].stack, left[0].sp);
        left
    }

    /// A seen exit: the table is cut back to `upto`, and what it lets go is let go.
    fn cut(&mut self, upto: u64, slip: Slip) {
        let held = &mut self.held;
        self.table.cut(upto, Self::fault(slip), |_, take| {
            held.retain(|&t| t != take)
        });
    }

    /// `false`: there was no room, so nothing happened.
    fn step(&mut self, event: Event, slip: Slip) -> Result<bool, String> {
        match event {
            Event::Call(_) | Event::Wait => {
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
                    self.prune(sp + k, slip);
                    let val = id * 2 + k;
                    if !self.push(id * 2 + k, stack, sp + k, val) {
                        return Ok(false);
                    }
                    if matches!(event, Event::Call(_)) {
                        self.held.push(val);
                    }
                }
                let what = match event {
                    Event::Call(n) => What::Call(n),
                    _ => What::Wait,
                };
                self.live.push(Frame {
                    what,
                    id,
                    stack,
                    sp: under,
                    frame: (stack, sp),
                });
            }
            Event::Return => {
                let f = *self.live.last().unwrap();
                self.live.pop();
                (self.stack, self.sp) = (f.stack, f.sp);
                for k in (0..2).rev() {
                    let id = f.id * 2 + k;
                    if let Some(take) = self.table.get(id) {
                        self.held.retain(|&t| t != take);
                        self.table.remove(id);
                    }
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
                // (sparse: an entry only if something of the library's lies under the context)
                let plain = self.live.iter().all(|f| matches!(f.what, What::Handler(_)));
                let skip =
                    plain && slip == Slip::PlainDeliveryKeeps || own && slip == Slip::DeliveryKeeps;
                if !skip {
                    self.prune(at, slip);
                }
                if !plain && !self.push(id * 2, to, at, id * 2) {
                    return Ok(false);
                }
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
                // (no entry is put: none is in the way)
                self.prune(u64::MAX, slip);
                let What::Handler(entered) = f.what else {
                    unreachable!()
                };
                match self.table.at(stack, at) {
                    Some((id, _)) if entered && id == f.id * 2 => self.cut(id - 1, slip),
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
                    self.table.newest(),
                    self.live.last().map_or(0, |f| f.id),
                ));
            }
            Event::Longjmp => {
                let (n, stack, sp, upto, _) = self.jmp.unwrap();
                let left: Vec<Frame> = self.live.split_off(n);
                (self.stack, self.sp) = (stack, sp);
                self.cut(upto, slip);
                for f in left {
                    for k in 0..2 {
                        let id = f.id * 2 + k;
                        if self.table.get(id).is_some() {
                            return Err(format!("siglongjmp leaves the entry {id}"));
                        }
                    }
                }
            }
            Event::Deeper => self.sp -= FRAME,
            Event::Elsewhere => (self.stack, self.sp) = (Stack::Other, BASE[2]),
            Event::End => {
                if slip == Slip::EndByEntries {
                    let held = &mut self.held;
                    self.table
                        .cut(0, Fault::None, |_, take| held.retain(|&t| t != take));
                } else {
                    self.held.clear();
                    self.table.cut(0, Fault::None, |_, _| {});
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
            let n = match f.what {
                What::Call(n) => n,
                What::Wait => 1,
                What::Handler(entered) => u8::from(entered),
            };
            for k in 0..u64::from(n) {
                let id = f.id * 2 + k;
                if self.table.get(id).is_none() {
                    return Err(format!("the live {:?} {} has no entry", f.what, f.id));
                }
                if matches!(f.what, What::Call(_)) && !self.held.contains(&id) {
                    return Err(format!("the live call {}'s stream is let go", f.id));
                }
            }
        }
        // (what is dead by place or by stack does not stay past the next push that stands above it)
        let mut next = self.table;
        next.prune(
            self.stack,
            self.sp,
            self.sp.wrapping_sub(FRAME),
            Fault::None,
        );
        for i in 0..next.len() {
            let (id, k, _) = next.entry(i).unwrap();
            if k.stack == self.stack && k.stack != Stack::Other && k.at < self.sp {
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
    ] {
        match run(slip, DEPTH) {
            Err(m) => println!("{slip:?}: {m}"),
            Ok(_) => panic!("{slip:?}: not caught"),
        }
    }
}

/// A full table takes no more and keeps what it has.
#[test]
fn a_full_table_refuses() {
    let mut t: Table<u64> = Table::default();
    let key = |at| Key {
        stack: Stack::Own,
        at,
        pinned: false,
    };
    for i in 0..CAP as u64 {
        assert!(t.push(i + 1, key(100 - i), i));
    }
    assert!(!t.push(99, key(1), 0));
    assert_eq!(t.len(), CAP);
    // (a push that stands above them all makes room)
    t.prune(Stack::Own, 200, 196, Fault::None);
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
