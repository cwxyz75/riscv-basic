//! AVR6 (OD417, PG4): every state of a swap read ends by an event or is NO_MEMORY at once, against a reference. A seeded machine: frames, a window and a channel
//! per area, writes and reads in flight, waiters in the states of the ticket's table (S1 request unwritten, S2 read in flight, S3 no window page, S4 no frame with a
//! write in flight, S5 no frame with none), and the events that end them: an answer to a read or a write, the pager's read of its channel, an area's death, a
//! decommit of a waiter's page, the destruction of a waiter's VMO (no flush: its own pending event ends it), a frame taken or given back by a stranger, and the memory worker's unit.
//!
//! The rules under test are `kcore::starved`'s (`starve`, `write_began`, `write_ended`, `marked`, `Entry`: the kernel's `ksys::pager::starved_entry` and
//! `ksys::swap::swap_answer` run the same), over `core`'s atomics. The machine around them is written here and follows the ticket's table, not the kernel's code:
//! the oracle (`check`) states, after **every** step, what must hold, whatever the schedule of events:
//!
//! * **no waiter is left with no pending event**: S1 has a message in the channel for the pager to read, S2 a read in flight on its area, S3 an I/O in flight on its
//!   area (an answer frees a window page), S4 a write in flight or the unit queued;
//! * **NO_MEMORY only for want of a frame**: a waiter ended NO_MEMORY saw no free frame and no write in flight at that step (the machine was out of memory *then*);
//! * **the frames balance**: free + held by reads + held by writes + held by strangers is the machine's, always;
//! * a **unit** left queued after its waiter ended by another event is harmless (it finds nothing), and is run or not at the seed's will.
//!
//! And at the end of every seed the machine is **drained** (every event that is pending happens, in a seeded order): every waiter must then have ended. A rule that
//! leaves a waiter with no event (the negative control `fault-swap-keep-s5` keeps a waiter of S5) fails the first check, or this one.
//!
//!   cargo test -p kcore --test swap_events        (and with `--features fault-swap-keep-s5`: must FAIL)
mod common;
use common::Rng;
use kcore::starved::{self, Entry, Next, Who};
use std::sync::atomic::{AtomicU32, AtomicU64};

const AREAS: usize = 3;
const WINDOW: u32 = 2;
const CAP: u32 = 2;
const FRAMES: u64 = 4;
const SEEDS: u64 = 600;
const STEPS: u32 = 80;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum St {
    /// S1: the request is not written (the channel was full).
    Unsent,
    /// S2: the read is in flight (its frame and window page are held).
    InFlight,
    /// S3: no window page.
    NoWindow,
    /// S4 (or S5 in the making): no frame.
    Starved,
    Ended(Res),
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Res {
    Ok,
    NoMemory,
    PeerClosed,
    Again,
}

#[derive(Clone, Debug)]
struct Waiter {
    area: usize,
    page: u64,
    prio: u8,
    st: St,
    /// The waiter's VMO was destroyed (F6): nothing ends its wait at once; the first look the area makes at it finds the page gone and ends it "look again".
    gone: bool,
}

#[derive(Default, Clone)]
struct Area {
    alive: bool,
    window_free: u32,
    /// Messages the channel can still take.
    room: u32,
    reads: u32,
    writes: u32,
    /// Reads in flight whose waiters were ended by a decommit ("look again"): the I/O stays until answered, as the kernel's does; unsent, or sent.
    orphans_unsent: u32,
    orphans_sent: u32,
}

struct M {
    free: u64,
    strangers: u64,
    areas: Vec<Area>,
    ws: Vec<Waiter>,
    /// Pages the passes may write out (a page in memory the kernel can put on swap).
    swappable: u32,
    unit: bool,
    /// Frames that became pages (a read answered).
    resident: u64,
    // the real rules' cells
    marks: [AtomicU32; AREAS],
    writes: AtomicU64,
    next_page: u64,
    // the free frames and in-flight counts seen at each NO_MEMORY: (free, writes)
    no_memory_saw: Vec<(u64, u64)>,
}

impl M {
    fn new() -> M {
        M {
            free: FRAMES,
            strangers: 0,
            areas: (0..AREAS)
                .map(|_| Area {
                    alive: true,
                    window_free: WINDOW,
                    room: CAP,
                    reads: 0,
                    writes: 0,
                    orphans_unsent: 0,
                    orphans_sent: 0,
                })
                .collect(),
            ws: Vec::new(),
            swappable: 0,
            unit: false,
            resident: 0,
            marks: [const { AtomicU32::new(0) }; AREAS],
            writes: AtomicU64::new(0),
            next_page: 0,
            no_memory_saw: Vec::new(),
        }
    }

    fn end(&mut self, i: usize, r: Res) {
        if r == Res::NoMemory {
            self.no_memory_saw
                .push((self.free, starved::in_flight(&self.writes)));
        }
        self.ws[i].st = St::Ended(r);
    }

    /// One pass (a thread's own, or the unit's): write out a page if one can go (a window page, room in the channel, a swappable page): the frame stays held
    /// until the answer.
    fn pass(&mut self) {
        for a in 0..AREAS {
            if self.swappable == 0 {
                return;
            }
            let ar = &mut self.areas[a];
            if ar.alive && ar.window_free > 0 && ar.room > 0 {
                ar.window_free -= 1;
                ar.room -= 1;
                ar.writes += 1;
                self.swappable -= 1;
                starved::write_began(&self.writes);
                return;
            }
        }
    }

    /// `pager_flush_as` of one area: send what is unsent, then begin the oldest waiter's read that is not begun, by the rules of the table.
    fn flush(&mut self, area: usize, who: Who) {
        if !self.areas[area].alive {
            return;
        }
        // S1: the unsent requests go out as the channel has room
        for i in 0..self.ws.len() {
            if self.ws[i].area == area && self.ws[i].st == St::Unsent && self.areas[area].room > 0 {
                self.areas[area].room -= 1;
                self.ws[i].st = St::InFlight;
            }
        }
        while self.areas[area].orphans_unsent > 0 && self.areas[area].room > 0 {
            self.areas[area].orphans_unsent -= 1;
            self.areas[area].orphans_sent += 1;
            self.areas[area].room -= 1;
        }
        let mut e = Entry::default();
        loop {
            let Some(i) = self
                .ws
                .iter()
                .position(|w| w.area == area && matches!(w.st, St::NoWindow | St::Starved))
            else {
                // (no waiter left to begin: the mark goes, as `area_read_step` clears it)
                starved::clear(&self.marks[area]);
                return;
            };
            if self.ws[i].gone {
                // (`in_begin` finds the VMO gone: the page's waiters look again; the next one is the head)
                let page = self.ws[i].page;
                for k in 0..self.ws.len() {
                    if self.ws[k].area == area
                        && self.ws[k].page == page
                        && matches!(self.ws[k].st, St::NoWindow | St::Starved)
                    {
                        self.end(k, Res::Again);
                    }
                }
                continue;
            }
            if self.areas[area].window_free == 0 {
                self.ws[i].st = St::NoWindow;
                return;
            }
            if self.free > 0 {
                self.free -= 1;
                self.areas[area].window_free -= 1;
                self.areas[area].reads += 1;
                e.began();
                if self.areas[area].room > 0 {
                    self.areas[area].room -= 1;
                    self.ws[i].st = St::InFlight;
                } else {
                    self.ws[i].st = St::Unsent;
                    // (the request is claimed by the next flush, which the channel's read causes)
                }
                continue;
            }
            // no frame: the mark, then the count (the rule)
            self.ws[i].st = St::Starved;
            let prio = self.ws[i].prio;
            let n = starved::starve(&self.marks[area], &self.writes, prio);
            let key = (0, self.ws[i].page);
            let mut next = e.decide(who, n, key);
            loop {
                match next {
                    Next::Stop => return,
                    Next::QueueUnit => {
                        self.unit = true;
                        return;
                    }
                    Next::Pass => {
                        self.pass();
                        next = e.after_pass(starved::in_flight(&self.writes));
                    }
                    Next::Retry => break,
                    Next::NoMemory => {
                        let page = self.ws[i].page;
                        for k in 0..self.ws.len() {
                            if self.ws[k].area == area
                                && self.ws[k].page == page
                                && matches!(self.ws[k].st, St::Starved)
                            {
                                self.end(k, Res::NoMemory);
                            }
                        }
                        break;
                    }
                }
            }
        }
    }

    /// The flush of every marked area (`ksys::swap::starved_flush`), as a finder that is no waiter.
    fn flush_marked(&mut self, skip: Option<usize>) {
        let mut set = Vec::new();
        starved::marked(&self.marks, &mut |a| set.push(a));
        for a in set {
            if Some(a) != skip {
                self.flush(a, Who::Flush);
            }
        }
    }

    fn begin(&mut self, area: usize, prio: u8) {
        if !self.areas[area].alive {
            return;
        }
        self.next_page += 1;
        self.ws.push(Waiter {
            area,
            page: self.next_page,
            prio,
            st: St::NoWindow,
            gone: false,
        });
        self.flush(area, Who::Waiter);
    }

    fn read_answer(&mut self, area: usize) {
        let Some(i) = self
            .ws
            .iter()
            .position(|w| w.area == area && w.st == St::InFlight)
        else {
            // (a read whose waiters are gone: its frame goes back, its window page is free, the area and the starved are flushed)
            if self.areas[area].orphans_sent > 0 {
                self.areas[area].orphans_sent -= 1;
                self.areas[area].reads -= 1;
                self.areas[area].window_free += 1;
                self.free += 1;
                self.flush(area, Who::Flush);
                self.flush_marked(Some(area));
            }
            return;
        };
        let page = self.ws[i].page;
        // (the answer ends the page's waiters, frees its window page; the frame becomes the page's)
        self.areas[area].reads -= 1;
        self.areas[area].window_free += 1;
        self.resident += 1;
        for k in 0..self.ws.len() {
            if self.ws[k].page == page && self.ws[k].st == St::InFlight {
                self.end(k, Res::Ok);
            }
        }
        // (any answer on the area flushes it: S3's event)
        self.flush(area, Who::Flush);
    }

    fn write_answer(&mut self, area: usize) {
        if self.areas[area].writes == 0 {
            return;
        }
        // the frame is freed, **then** the count goes down, then the marks are looked at (`swap_answer`)
        self.areas[area].writes -= 1;
        self.areas[area].window_free += 1;
        self.free += 1;
        starved::write_ended(&self.writes);
        self.flush(area, Who::Flush);
        self.flush_marked(Some(area));
    }

    fn channel_read(&mut self, area: usize) {
        let held = self.areas[area].reads + self.areas[area].writes;
        // (messages in the channel: those sent and not read; the pager reads one)
        let sent = CAP - self.areas[area].room;
        if !self.areas[area].alive || sent == 0 || held == 0 && sent == 0 {
            return;
        }
        self.areas[area].room += 1;
        self.flush(area, Who::Flush);
    }

    fn death(&mut self, area: usize) {
        if !self.areas[area].alive {
            return;
        }
        let writes = self.areas[area].writes;
        let reads = self.areas[area].reads;
        self.areas[area].alive = false;
        self.free += u64::from(reads);
        for _ in 0..writes {
            // (a write undone: the page keeps its frame, the count goes down)
            starved::write_ended(&self.writes);
            self.swappable += 1;
        }
        self.areas[area].reads = 0;
        self.areas[area].writes = 0;
        self.areas[area].orphans_sent = 0;
        self.areas[area].orphans_unsent = 0;
        starved::clear(&self.marks[area]);
        for k in 0..self.ws.len() {
            if self.ws[k].area == area && !matches!(self.ws[k].st, St::Ended(_)) {
                self.end(k, Res::PeerClosed);
            }
        }
        // (`swap_died`: the room waits look again, the starved areas are flushed)
        self.flush_marked(None);
    }

    fn decommit(&mut self, k: usize) {
        if matches!(self.ws[k].st, St::Ended(_)) {
            return;
        }
        let (page, area) = (self.ws[k].page, self.ws[k].area);
        for j in 0..self.ws.len() {
            if self.ws[j].page == page && !matches!(self.ws[j].st, St::Ended(_)) {
                // (the read in flight for the page stays, an orphan: its answer frees the frame and the window page, as the kernel's finds no waiter)
                match self.ws[j].st {
                    St::InFlight => self.areas[area].orphans_sent += 1,
                    St::Unsent => self.areas[area].orphans_unsent += 1,
                    _ => {}
                }
                self.end(j, Res::Again);
            }
        }
        // (the call flushes the area: the waiters behind the ended ones are the heads now)
        self.flush(area, Who::Flush);
    }

    /// A waiter's VMO is destroyed (F6): **no flush, no wake** (a VMO's destruction does not name the swap areas): its waiter has its own pending event, and the
    /// area's next look at it finds the page gone.
    fn destroy(&mut self, k: usize) {
        let page = self.ws[k].page;
        for w in &mut self.ws {
            if w.page == page {
                w.gone = true;
            }
        }
    }

    fn stranger_takes(&mut self) {
        if self.free > 0 {
            self.free -= 1;
            self.strangers += 1;
        }
    }

    fn stranger_gives(&mut self) {
        if self.strangers > 0 {
            self.strangers -= 1;
            self.free += 1;
            // (a frame freed by a stranger is no event of ours: the machine's own wake is the frame database's, T298; the starved read waits for its write's answer)
        }
    }

    fn run_unit(&mut self) {
        if !self.unit {
            return;
        }
        self.unit = false;
        self.pass();
        let mut set = Vec::new();
        starved::marked(&self.marks, &mut |a| set.push(a));
        for a in set {
            self.flush(a, Who::Worker);
        }
    }

    /// The oracle, after every step.
    fn check(&self, seed: u64, step: u32) {
        let at = format!("seed {seed} step {step}");
        let held_reads: u64 = self.areas.iter().map(|a| u64::from(a.reads)).sum();
        let held_writes: u64 = self.areas.iter().map(|a| u64::from(a.writes)).sum();
        // (a write undone by a death leaves its page's frame with the page: `swappable` pages hold frames of their own, outside the machine's pool here)
        assert_eq!(
            self.free + held_reads + held_writes + self.strangers + u64::from(self.swappable) + self.resident,
            FRAMES,
            "{at}: the frames balance (free, held by reads, by writes, by strangers, by the pages a pass may write out)"
        );
        assert_eq!(
            starved::in_flight(&self.writes),
            held_writes,
            "{at}: the count of writes in flight is the writes in flight"
        );
        for w in &self.ws {
            let a = &self.areas[w.area];
            match w.st {
                St::Unsent => assert!(a.room < CAP, "{at}: {w:?} unsent with an empty channel"),
                St::InFlight => assert!(a.reads > 0, "{at}: {w:?} in flight with no read"),
                // (a waiter behind a starved one has not been looked at: the head's event is its own; the head is checked on its own)
                St::NoWindow if a.window_free > 0 => assert!(
                    self.ws.iter().any(|h| h.area == w.area && h.st == St::Starved),
                    "{at}: {w:?} has a window page and is not begun, with no starved head before it"
                ),
                St::NoWindow => assert!(
                    a.reads + a.writes > 0,
                    "{at}: {w:?} waits for a window page that nothing will free (area {:?} free {})", (a.alive, a.window_free, a.room, a.reads, a.writes, a.orphans_sent, a.orphans_unsent), self.free
                ),
                St::Starved => assert!(
                    held_writes > 0 || self.unit,
                    "{at}: {w:?} is left starved with no write in flight and no unit queued: no event will end it"
                ),
                St::Ended(_) => {}
            }
        }
        for (free, writes) in &self.no_memory_saw {
            assert!(
                *free == 0 && *writes == 0,
                "{at}: a waiter was ended NO_MEMORY with {free} frames free and {writes} writes in flight"
            );
        }
    }

    /// Every pending event happens, in a seeded order: the machine ends in rest, with no waiter left.
    fn drain(&mut self, rng: &mut Rng, seed: u64) {
        for round in 0..2000u32 {
            let mut did = false;
            let mut order: Vec<usize> = (0..AREAS).collect();
            for i in (1..order.len()).rev() {
                order.swap(i, (rng.next() as usize) % (i + 1));
            }
            for a in order {
                if self.areas[a].room < CAP {
                    self.channel_read(a);
                    did = true;
                }
                if self.areas[a].reads > 0
                    && (self.areas[a].orphans_sent > 0
                        || self.ws.iter().any(|w| w.area == a && w.st == St::InFlight))
                {
                    self.read_answer(a);
                    did = true;
                } else if self.areas[a].writes > 0 {
                    self.write_answer(a);
                    did = true;
                }
                self.check(seed, 1000 + round);
            }
            if self.unit {
                self.run_unit();
                did = true;
                self.check(seed, 1000 + round);
            }
            if !did {
                break;
            }
        }
        for w in &self.ws {
            assert!(
                matches!(w.st, St::Ended(_)),
                "seed {seed}: drained, and {w:?} is not ended: no event is left for it"
            );
        }
    }
}

fn run(seed: u64) {
    let mut rng = Rng::new(seed);
    let mut m = M::new();
    m.swappable = (rng.next() % 3) as u32;
    m.free -= u64::from(m.swappable);
    for step in 0..STEPS {
        let a = (rng.next() as usize) % AREAS;
        match rng.next() % 12 {
            0..=2 => m.begin(a, (rng.next() % 4) as u8),
            3 => m.read_answer(a),
            4 | 5 => m.write_answer(a),
            6 => m.channel_read(a),
            7 => m.stranger_takes(),
            8 => m.stranger_gives(),
            9 => {
                if rng.next().is_multiple_of(6) {
                    m.death(a)
                } else if !m.ws.is_empty() {
                    let k = (rng.next() as usize) % m.ws.len();
                    m.decommit(k)
                }
            }
            10 => {
                if !m.ws.is_empty() {
                    let k = (rng.next() as usize) % m.ws.len();
                    m.destroy(k)
                }
            }
            _ => m.run_unit(),
        }
        m.check(seed, step);
    }
    m.drain(&mut rng, seed);
}

#[test]
fn every_state_of_a_swap_read_ends_by_an_event_or_is_no_memory_at_once() {
    for seed in 0..SEEDS {
        run(seed);
    }
}

#[test]
fn a_machine_out_of_frames_with_nothing_in_flight_ends_the_read_no_memory() {
    // (S5 by hand: the strangers hold every frame, nothing to write out)
    let mut m = M::new();
    m.free = 0;
    m.strangers = FRAMES;
    m.begin(0, 2);
    assert_eq!(m.ws[0].st, St::Ended(Res::NoMemory));
    assert_eq!(m.no_memory_saw, vec![(0, 0)]);
    m.check(0, 0);
}

#[test]
fn a_write_in_flight_keeps_the_read_for_its_answer_on_another_area() {
    // (S4 by hand: the read is on area 0 with no frame, a write is in flight on area 1; the answer on area 1 flushes area 0, which begins the read)
    let mut m = M::new();
    m.free = 0;
    m.strangers = FRAMES - 1;
    // the write: a frame held by a page whose write is on area 1
    m.areas[1].window_free -= 1;
    m.areas[1].room -= 1;
    m.areas[1].writes = 1;
    starved::write_began(&m.writes);
    m.begin(0, 1);
    assert_eq!(
        m.ws[0].st,
        St::Starved,
        "no frame, a write in flight: it waits"
    );
    m.check(0, 0);
    m.write_answer(1);
    assert_eq!(
        m.ws[0].st,
        St::InFlight,
        "the answer on the other area flushed area 0"
    );
    m.check(0, 1);
    m.read_answer(0);
    assert_eq!(m.ws[0].st, St::Ended(Res::Ok));
    m.check(0, 2);
}
