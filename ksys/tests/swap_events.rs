//! AVR6 (OD417, PG4): a swap read waits with **no deadline**, so a schedule on which a waiter is never woken is the failure (shuttle reports every thread
//! blocked). The protocol is the kernel's own (`ksys::pager::starved_entry`, `ksys::swap::swap_answer` and `swap_died`) over `kcore::starved`'s rules (`starve`,
//! `write_began`, `write_ended`, `answer_set`, `Entry`), the same functions the kernel runs; the cells are shuttle's (a newtype that implements `Cell32` and `Cell64`),
//! the pager's `OBJ` of each area is a mutex and the sleep of a waiter is a condition variable with **no timeout**.
//!
//! The world: two swap areas of one window page each, a machine of one frame that a stranger may take and keep, a write in flight on area 1 whose frame is the only
//! one that can come free, and on area 0 two reads (pages 1 and 2: the second finds no window page while the first holds it, S3). The threads:
//!
//! * **two waiters** on area 0 (they begin their reads, flush the area as a finder that is a waiter, then sleep until their result: no timeout);
//! * **the swap pager**, which answers the requests of both areas in the order it gets them (a write frees its frame, **then** lowers the count, then flushes its own
//!   area and every marked one; a read frees its window page, ends its waiters and flushes);
//! * **a stranger** that takes the one frame if it is free at the time;
//! * (with a death) **area 1's death**: its write undone, the count down, the marked areas flushed;
//! * **the memory worker's unit**, which runs when a flush queued it (nothing to write out: a starved read it finds is S5).
//!
//! Every schedule must end both waiters: `Ok` (its page read), `NoMemory` (**only** with the machine out of frames and nothing in flight at that moment: asserted),
//! never a hang. Negative controls (must FAIL): `--features fault-swap-flush-own-only`, the answer flushes only its own area (the read starved on area 0 is never
//! begun by the write answered on area 1: the waiter sleeps for ever); `--features fault-swap-keep-s5`, a read with no frame and nothing in flight keeps its waiter;
//! `--features fault-starved-count-first`, the entry loads the count before it sets the mark.
//!
//!   cargo test -p ksys --test swap_events
use kcore::starved::{self, Cell32, Cell64, Entry, Next, Who};
use shuttle::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use shuttle::sync::{Condvar, Mutex};
use shuttle::thread;
use std::collections::VecDeque;
use std::sync::Arc;

struct S32(AtomicU32);
struct S64(AtomicU64);

impl Cell32 for S32 {
    fn load_sc(&self) -> u32 {
        self.0.load(Ordering::SeqCst)
    }
    fn raise_sc(&self, v: u32) {
        self.0.fetch_max(v, Ordering::SeqCst);
    }
    fn zero_sc(&self) {
        self.0.store(0, Ordering::SeqCst);
    }
}

impl Cell64 for S64 {
    fn load_sc(&self) -> u64 {
        self.0.load(Ordering::SeqCst)
    }
    fn up_sc(&self) {
        self.0.fetch_add(1, Ordering::SeqCst);
    }
    fn down_sc(&self) {
        let mut n = self.0.load(Ordering::SeqCst);
        while n > 0 {
            match self
                .0
                .compare_exchange(n, n - 1, Ordering::SeqCst, Ordering::SeqCst)
            {
                Ok(_) => return,
                Err(now) => n = now,
            }
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Res {
    Ok,
    NoMemory,
    PeerClosed,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Kind {
    Write,
    Read,
}

struct Waiter {
    id: usize,
    /// The window index of its read once begun.
    reading: Option<usize>,
}

struct Area {
    alive: bool,
    window_free: u32,
    waiters: Vec<Waiter>,
    /// The I/O in flight: (window index, kind).
    ios: Vec<(usize, Kind)>,
}

#[derive(Default)]
struct Reqs {
    q: VecDeque<(usize, usize)>,
    stop: bool,
}

#[derive(Default)]
struct Unit {
    queued: bool,
    stop: bool,
}

struct World {
    areas: [Mutex<Area>; 2],
    frames: Mutex<u64>,
    marks: [S32; 2],
    writes: S64,
    reqs: (Mutex<Reqs>, Condvar),
    unit: (Mutex<Unit>, Condvar),
    /// Each waiter's result and its sleep.
    results: [(Mutex<Option<Res>>, Condvar); 2],
    /// A stranger took the frame.
    stolen: Mutex<bool>,
}

impl World {
    fn end(&self, id: usize, r: Res) {
        let (m, cv) = &self.results[id];
        *m.lock().unwrap() = Some(r);
        cv.notify_all();
    }

    fn take_frame(&self) -> bool {
        let mut f = self.frames.lock().unwrap();
        if *f > 0 {
            *f -= 1;
            true
        } else {
            false
        }
    }

    fn send(&self, area: usize, idx: usize) {
        let (m, cv) = &self.reqs;
        m.lock().unwrap().q.push_back((area, idx));
        cv.notify_all();
    }

    fn queue_unit(&self) {
        let (m, cv) = &self.unit;
        m.lock().unwrap().queued = true;
        cv.notify_all();
    }

    /// `pager_flush_as` of one area: the oldest waiter's read is begun: a window page and a frame; the rules of the starved state when there is none.
    fn flush(&self, area: usize, who: Who) {
        let mut e = Entry::default();
        let mut a = self.areas[area].lock().unwrap();
        if !a.alive {
            return;
        }
        loop {
            let Some(i) = a.waiters.iter().position(|w| w.reading.is_none()) else {
                starved::clear(&self.marks[area]);
                return;
            };
            if a.window_free == 0 {
                // S3: an answer on this area frees a window page and flushes it
                return;
            }
            if self.take_frame() {
                a.window_free -= 1;
                let idx = 4 * area + i;
                a.waiters[i].reading = Some(idx);
                a.ios.push((idx, Kind::Read));
                e.began();
                self.send(area, idx);
                continue;
            }
            let n = starved::starve(&self.marks[area], &self.writes, 0);
            let mut next = e.decide(who, n, (0, i as u64));
            loop {
                match next {
                    Next::Stop => return,
                    Next::QueueUnit => {
                        self.queue_unit();
                        return;
                    }
                    Next::Pass => {
                        // (nothing to write out in this world)
                        next = e.after_pass(starved::in_flight(&self.writes));
                    }
                    Next::Retry => break,
                    Next::NoMemory => {
                        let w = a.waiters.remove(i);
                        // (the machine is out of memory now: no frame is free, none is on its way)
                        assert_eq!(
                            *self.frames.lock().unwrap(),
                            0,
                            "NO_MEMORY with a frame free"
                        );
                        assert_eq!(
                            starved::in_flight(&self.writes),
                            0,
                            "NO_MEMORY with a write in flight"
                        );
                        self.end(w.id, Res::NoMemory);
                        break;
                    }
                }
            }
        }
    }

    /// What follows an answer: the answering area flushed, then every marked area (`ksys::swap::starved_flush`).
    fn after_answer(&self, own: usize) {
        self.flush(own, Who::Flush);
        let set = starved::answer_set(&self.marks);
        for i in 0..2 {
            if i != own && (set >> i) & 1 == 1 {
                self.flush(i, Who::Flush);
            }
        }
    }

    /// The swap pager's answer to the request on window index `idx` of `area` (`swap_answer`).
    fn answer(&self, area: usize, idx: usize) {
        {
            let mut a = self.areas[area].lock().unwrap();
            let Some(p) = a.ios.iter().position(|&(i, _)| i == idx) else {
                return; // (the area died: its I/O was undone)
            };
            let (_, kind) = a.ios.remove(p);
            a.window_free += 1;
            match kind {
                Kind::Write => {
                    // the frame is freed, **then** the count goes down (inside the hold)
                    *self.frames.lock().unwrap() += 1;
                    starved::write_ended(&self.writes);
                }
                Kind::Read => {
                    if let Some(k) = a.waiters.iter().position(|w| w.reading == Some(idx)) {
                        let w = a.waiters.remove(k);
                        self.end(w.id, Res::Ok);
                    }
                }
            }
        }
        self.after_answer(area);
    }

    /// `swap_died`: the area's I/O undone (a write: the page keeps its frame, the count goes down), its waiters ended, the starved areas flushed.
    fn death(&self, area: usize) {
        {
            let mut a = self.areas[area].lock().unwrap();
            a.alive = false;
            for (_, kind) in std::mem::take(&mut a.ios) {
                if kind == Kind::Write {
                    starved::write_ended(&self.writes);
                } else {
                    *self.frames.lock().unwrap() += 1;
                }
            }
            for w in std::mem::take(&mut a.waiters) {
                self.end(w.id, Res::PeerClosed);
            }
            starved::clear(&self.marks[area]);
        }
        let set = starved::answer_set(&self.marks);
        for i in 0..2 {
            if i != area && (set >> i) & 1 == 1 {
                self.flush(i, Who::Flush);
            }
        }
    }
}

fn model(with_death: bool, with_stranger: bool, nwait: usize) {
    let world = Arc::new(World {
        areas: [
            Mutex::new(Area {
                alive: true,
                window_free: 1,
                waiters: (0..nwait).map(|id| Waiter { id, reading: None }).collect(),
                ios: vec![],
            }),
            Mutex::new(Area {
                alive: true,
                window_free: 0,
                waiters: vec![],
                // the write in flight on area 1: its frame is the one that comes free
                ios: vec![(100, Kind::Write)],
            }),
        ],
        frames: Mutex::new(0),
        marks: [S32(AtomicU32::new(0)), S32(AtomicU32::new(0))],
        writes: S64(AtomicU64::new(0)),
        reqs: (
            Mutex::new(Reqs {
                q: VecDeque::from([(1, 100)]),
                stop: false,
            }),
            Condvar::new(),
        ),
        unit: (Mutex::new(Unit::default()), Condvar::new()),
        results: [
            (Mutex::new(None), Condvar::new()),
            (Mutex::new(None), Condvar::new()),
        ],
        stolen: Mutex::new(false),
    });
    starved::write_began(&world.writes);
    // the swap pager
    let pager = {
        let w = world.clone();
        thread::spawn(move || loop {
            let (area, idx) = {
                let (m, cv) = &w.reqs;
                let mut g = m.lock().unwrap();
                loop {
                    if let Some(r) = g.q.pop_front() {
                        break r;
                    }
                    if g.stop {
                        return;
                    }
                    g = cv.wait(g).unwrap();
                }
            };
            w.answer(area, idx);
        })
    };
    // the memory worker's unit
    let unit = {
        let w = world.clone();
        thread::spawn(move || loop {
            {
                let (m, cv) = &w.unit;
                let mut g = m.lock().unwrap();
                loop {
                    if g.queued {
                        g.queued = false;
                        break;
                    }
                    if g.stop {
                        return;
                    }
                    g = cv.wait(g).unwrap();
                }
            }
            // (its pass wrote nothing out; the areas marked starved are flushed as the worker's)
            let mut set = Vec::new();
            starved::marked(&w.marks, &mut |i| set.push(i));
            for i in set {
                w.flush(i, Who::Worker);
            }
        })
    };
    let stranger = with_stranger.then(|| {
        let w = world.clone();
        thread::spawn(move || {
            if w.take_frame() {
                *w.stolen.lock().unwrap() = true;
            }
        })
    });
    let killer = with_death.then(|| {
        let w = world.clone();
        thread::spawn(move || w.death(1))
    });
    // the waiters begin (each flushes the area as a finder that is a waiter) and sleep with no deadline until their result
    let waiters: Vec<_> = (0..nwait)
        .map(|id| {
            let w = world.clone();
            thread::spawn(move || {
                w.flush(0, Who::Waiter);
                let (m, cv) = &w.results[id];
                let mut g = m.lock().unwrap();
                while g.is_none() {
                    g = cv.wait(g).unwrap();
                }
                g.unwrap()
            })
        })
        .collect();
    let results: Vec<Res> = waiters.into_iter().map(|t| t.join().unwrap()).collect();
    for r in &results {
        // (area 0 never dies: a waiter is read or out of memory)
        assert!(matches!(r, Res::Ok | Res::NoMemory), "{r:?}");
    }
    if !with_stranger && !with_death && nwait == 1 {
        assert_eq!(
            results,
            vec![Res::Ok],
            "the one read gets the frame the write frees"
        );
    }
    if !with_stranger && !with_death {
        // (one frame comes free by the answer, and it is the first read's: the second finds none, nothing in flight: out of memory, or the first is read before)
        assert!(results.contains(&Res::Ok), "{results:?}");
    }
    if let Some(s) = stranger {
        s.join().unwrap();
    }
    if let Some(k) = killer {
        k.join().unwrap();
    }
    // (the pager and the unit are told to stop when everything else is over)
    {
        let (m, cv) = &world.reqs;
        m.lock().unwrap().stop = true;
        cv.notify_all();
    }
    {
        let (m, cv) = &world.unit;
        m.lock().unwrap().stop = true;
        cv.notify_all();
    }
    pager.join().unwrap();
    unit.join().unwrap();
}

fn explore(f: impl Fn() + Send + Sync + 'static) {
    let f = Arc::new(f);
    let (g, h) = (f.clone(), f.clone());
    shuttle::Runner::new(
        shuttle::scheduler::PctScheduler::new_from_seed(0, 3, 300),
        Default::default(),
    )
    .run(move || h());
    let n = 5000;
    shuttle::check_random(move || f(), n);
    shuttle::check_pct(move || g(), n, 3);
}

#[test]
#[cfg_attr(
    miri,
    ignore = "shuttle's coroutine stacks (the `generator` crate) call getrlimit and switch stacks, which Miri does not run"
)]
fn a_read_that_found_no_frame_is_begun_by_a_write_answered_on_another_area() {
    explore(|| model(false, false, 2));
}

#[test]
#[cfg_attr(
    miri,
    ignore = "shuttle's coroutine stacks (the `generator` crate) call getrlimit and switch stacks, which Miri does not run"
)]
fn a_stranger_taking_the_frame_ends_the_reads_no_memory_and_nothing_hangs() {
    explore(|| model(false, true, 2));
}

#[test]
#[cfg_attr(
    miri,
    ignore = "shuttle's coroutine stacks (the `generator` crate) call getrlimit and switch stacks, which Miri does not run"
)]
fn an_area_dying_with_the_write_in_flight_leaves_no_waiter_without_an_event() {
    explore(|| model(true, false, 2));
}

#[test]
#[cfg_attr(
    miri,
    ignore = "shuttle's coroutine stacks (the `generator` crate) call getrlimit and switch stacks, which Miri does not run"
)]
fn a_stranger_and_a_death_together() {
    explore(|| model(true, true, 2));
}

/// One reader alone: the write's frame is its, whatever the schedule between the entry's mark and count and the answer's count and loads of the marks. (With two
/// waiters the second one's own flush finds the frame the first one's lost wake left: this is the test that sees the lost wake itself.)
#[test]
#[cfg_attr(
    miri,
    ignore = "shuttle's coroutine stacks (the `generator` crate) call getrlimit and switch stacks, which Miri does not run"
)]
fn one_reader_alone_is_begun_by_the_frame_the_write_frees() {
    explore(|| model(false, false, 1));
}
