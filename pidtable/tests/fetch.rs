//! A connection whose writes are refused for room (Q-SGNPUSH, option A): the server raises a bit that means "ask me", and the holder
//! clears it, asks until there is nothing, and only then sleeps. Random interleavings of the two, with refusals of both and answers lost:
//! no notice is lost, what was told later is never handled before what was told earlier, and a holder that sleeps with its bit down and no
//! refusal of its own is owed nothing.

use pidtable::{flags, Message, Pid, Table, INIT};
use std::collections::VecDeque;

const USR1: u32 = 10;
const USR2: u32 = 12;

struct Rng(u64);

impl Rng {
    fn below(&mut self, n: u64) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0 % n
    }
}

/// What the client keeps: its connection's queue and bit, how many it has fetched, and whether a fetch of its was refused.
#[derive(Default)]
struct Client {
    queue: VecDeque<Message>,
    bit: bool,
    have: u32,
    refused: bool,
    /// The step the client is at: `Read` the queue, then `Look` at the bit, then `Ask` until nothing.
    asking: bool,
}

struct World {
    t: Table<()>,
    me: Pid,
    c: Client,
    /// For each signal, the step it was last raised at and the step the client last received it at.
    raised: [u64; 65],
    got: [u64; 65],
    children: Vec<Pid>,
    ends: Vec<Pid>,
    told_ends: Vec<Pid>,
    step: u64,
    /// Whether each child is stopped, and what the client last heard of it.
    stopped: [bool; 64],
    heard: [bool; 64],
}

impl World {
    fn new() -> World {
        let mut t = Table::new(()).unwrap();
        let me = t.reserve(INIT, 0, ()).unwrap();
        t.bind(me).unwrap();
        t.set_sets(me, 1 << (USR1 - 1) | 1 << (USR2 - 1), 0, 0)
            .unwrap();
        World {
            t,
            me,
            c: Client::default(),
            raised: [0; 65],
            got: [0; 65],
            children: Vec::new(),
            ends: Vec::new(),
            told_ends: Vec::new(),
            step: 0,
            stopped: [false; 64],
            heard: [false; 64],
        }
    }

    /// The server's turn of writing: each write may be refused for room.
    fn pump(&mut self, r: &mut Rng, refuse: bool) {
        for _ in 0..16 {
            let Some((p, m)) = self.t.next_message() else {
                return;
            };
            if p != self.me {
                self.t.written(p, m, &mut |_, _| {});
                continue;
            }
            if m == Message::Ask {
                self.c.bit = true;
            } else if refuse && r.below(3) == 0 {
                self.t.hold(p);
                continue;
            } else {
                self.c.queue.push_back(m);
            }
            self.t.written(p, m, &mut |_, _| {});
        }
    }

    fn handle(&mut self, m: Message) {
        match m {
            Message::Signal(s) => {
                self.got[s as usize] = self.step;
                self.t.ack(self.me, 1 << (s - 1));
            }
            Message::Exited { child, .. } => {
                assert!(!self.told_ends.contains(&child) || !self.ends.is_empty());
                self.told_ends.push(child);
            }
            Message::Ask => panic!("Ask is never a message"),
            Message::Stopped { child, .. } => self.heard[child as usize % 64] = true,
            Message::Continued { child, .. } => self.heard[child as usize % 64] = false,
            _ => {}
        }
    }

    /// One step of the client's reader. `lose`: the answer to a fetch may not arrive.
    fn client(&mut self, r: &mut Rng, lose: bool) {
        if !self.c.asking {
            if let Some(m) = self.c.queue.pop_front() {
                self.handle(m);
            } else if self.c.bit || self.c.refused {
                // cleared before it asks
                (self.c.bit, self.c.asking) = (false, true);
            }
            return;
        }
        if lose && r.below(5) == 0 {
            // the request is refused before it is taken, or its answer is lost
            if r.below(2) == 0 {
                self.t.writable(self.me);
                self.t.fetch(self.me, self.c.have, &mut |_, _| {});
            }
            (self.c.refused, self.c.asking) = (true, false);
            return;
        }
        // (a request of the connection's says it can be written to)
        self.t.writable(self.me);
        let (m, n) = self.t.fetch(self.me, self.c.have, &mut |_, _| {});
        match m {
            Some(m) => {
                assert_eq!(n, self.c.have.wrapping_add(1), "one at a time");
                self.c.have = n;
                // (what is in the queue was written before the server held this)
                while let Some(q) = self.c.queue.pop_front() {
                    self.handle(q);
                }
                self.handle(m);
            }
            None => (self.c.refused, self.c.asking) = (false, false),
        }
    }

    fn event(&mut self, r: &mut Rng) {
        match r.below(6) {
            4 | 5 => {
                if !self.children.is_empty() {
                    let c = self.children[r.below(self.children.len() as u64) as usize];
                    let to = !self.stopped[c as usize % 64];
                    self.stopped[c as usize % 64] = to;
                    self.t.stopped(c, to);
                }
            }
            0 | 1 => {
                let s = if r.below(2) == 0 { USR1 } else { USR2 };
                self.raised[s as usize] = self.step;
                self.t.raise(self.me, s);
            }
            2 if self.children.len() < 8 => {
                let c = self.t.reserve(self.me, flags::FORK, ()).unwrap();
                self.t.bind(c).unwrap();
                self.children.push(c);
            }
            _ => {
                if let Some(c) = self.children.pop() {
                    self.ends.push(c);
                    self.t.exit(c, 0, &mut |_, _| {});
                }
            }
        }
    }
}

#[test]
fn nothing_is_lost_when_writes_and_fetches_are_refused() {
    for seed in 1..=4000u64 {
        let mut r = Rng(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15));
        let mut w = World::new();
        for _ in 0..300 {
            w.step += 1;
            match r.below(3) {
                0 => w.event(&mut r),
                1 => w.pump(&mut r, true),
                _ => w.client(&mut r, true),
            }
        }
        // No more refusals. The client makes no call of its own unless a refusal told it to: the bit alone must wake it.
        for _ in 0..2000 {
            w.step += 1;
            w.pump(&mut r, false);
            w.client(&mut r, false);
        }
        assert!(
            !w.c.refused && !w.c.bit && w.c.queue.is_empty(),
            "seed {seed}: quiet"
        );
        for s in [USR1, USR2] {
            assert!(
                w.got[s as usize] >= w.raised[s as usize],
                "seed {seed}: signal {s} raised at {} and last received at {}",
                w.raised[s as usize],
                w.got[s as usize]
            );
        }
        // (heard in the order it was told: the last word of each child still there is what it is)
        for c in &w.children {
            assert_eq!(
                w.heard[*c as usize % 64],
                w.stopped[*c as usize % 64],
                "seed {seed}: what was last heard of {c}"
            );
        }
        for c in &w.ends {
            assert!(
                w.told_ends.contains(c),
                "seed {seed}: the end of {c} is lost"
            );
        }
    }
}

/// A connection that is held is offered only the bit, again for each thing newly owed, and is written to again after the fetch that
/// finds nothing.
#[test]
fn a_held_connection_is_told_to_ask() {
    let mut w = World::new();
    w.t.raise(w.me, USR1);
    let (p, m) = w.t.next_message().unwrap();
    assert_eq!((p, m), (w.me, Message::Signal(USR1)));
    w.t.hold(p);
    assert_eq!(w.t.next_message(), Some((w.me, Message::Ask)));
    w.t.written(w.me, Message::Ask, &mut |_, _| {});
    assert_eq!(w.t.next_message(), None);
    w.t.raise(w.me, USR2);
    assert_eq!(w.t.next_message(), Some((w.me, Message::Ask)));
    w.t.written(w.me, Message::Ask, &mut |_, _| {});
    let mut none = |_, _: ()| {};
    assert_eq!(
        w.t.fetch(w.me, 0, &mut none),
        (Some(Message::Signal(USR1)), 1)
    );
    // (the answer did not arrive: it is given again)
    assert_eq!(
        w.t.fetch(w.me, 0, &mut none),
        (Some(Message::Signal(USR1)), 1)
    );
    assert_eq!(
        w.t.fetch(w.me, 1, &mut none),
        (Some(Message::Signal(USR2)), 2)
    );
    assert_eq!(w.t.fetch(w.me, 2, &mut none), (None, 2));
    w.t.ack(w.me, u64::MAX);
    w.t.raise(w.me, USR1);
    assert_eq!(w.t.next_message(), Some((w.me, Message::Signal(USR1))));
}
