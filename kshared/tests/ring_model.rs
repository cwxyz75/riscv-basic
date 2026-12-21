//! `kshared::ring` (`rt::ring`, SIO1) on one thread: the host count (a busy ring makes no system call), one ring of the doorbell per sleep, the ring
//! against a queue across the indices' wrap, and a peer that writes what it likes into the shared memory. The orderings and the lost wakeup are
//! `ring_concurrency.rs`'s.
#![cfg(not(any(loom, shuttle)))]

use kshared::ring::{
    header, AtomicMem, Bell, Consumer, Error, Kind, Mem, Producer, Shape, Violation, Wait,
};
use std::cell::Cell;
use std::collections::VecDeque;
use std::sync::atomic::{fence, AtomicU32, Ordering};

/// A region that panics on any access outside itself.
struct Shm(Vec<AtomicU32>);

impl Shm {
    fn of(shape: Shape) -> Shm {
        let m = Shm((0..shape.bytes() / 4).map(|_| AtomicU32::new(0)).collect());
        shape.create(&m).unwrap();
        m
    }
    fn word(&self, off: usize) -> &AtomicU32 {
        assert!(off.is_multiple_of(4));
        &self.0[off / 4]
    }
}

impl Mem for Shm {
    fn load(&self, off: usize) -> u32 {
        self.word(off).load(Ordering::Acquire)
    }
    fn store(&self, off: usize, v: u32) {
        self.word(off).store(v, Ordering::Release)
    }
    fn fence(&self) {
        fence(Ordering::SeqCst)
    }
}

impl AtomicMem for Shm {
    fn cas(&self, off: usize, old: u32, new: u32) -> bool {
        self.word(off)
            .compare_exchange(old, new, Ordering::AcqRel, Ordering::Acquire)
            .is_ok()
    }
    fn add(&self, off: usize, n: u32) {
        self.word(off).fetch_add(n, Ordering::AcqRel);
    }
    fn bytes(&self) -> usize {
        self.0.len() * 4
    }
}

/// The system calls a side would make.
#[derive(Default)]
struct Count {
    wakes: Cell<u32>,
    waits: Cell<u32>,
    /// The next wakes fail.
    fail: Cell<bool>,
}

impl Bell for Count {
    type Error = ();
    fn wake(&self, _word: usize) -> Result<(), ()> {
        self.wakes.set(self.wakes.get() + 1);
        if self.fail.get() {
            Err(())
        } else {
            Ok(())
        }
    }
    fn wait(&self, _word: usize, _seen: u32, _deadline: u64) -> Result<Wait, ()> {
        self.waits.set(self.waits.get() + 1);
        Ok(Wait::TimedOut)
    }
}

impl Count {
    fn calls(&self) -> u32 {
        self.wakes.get() + self.waits.get()
    }
}

fn shape(kind: Kind, capacity: u32) -> Shape {
    Shape::new(kind, capacity, 2).unwrap()
}

const KINDS: [Kind; 2] = [Kind::Spsc, Kind::Mpsc];

#[test]
fn a_busy_producer_and_consumer_make_no_system_call() {
    for kind in KINDS {
        let s = shape(kind, 16);
        let m = Shm::of(s);
        let mut p = Producer::attach(&m, s).unwrap();
        let mut c = Consumer::attach(&m, s).unwrap();
        let bell = Count::default();
        let (mut sent, mut got) = (0u32, 0u32);
        let n = 10_000u32;
        let mut burst = 1;
        while got < n {
            // (bursts of 1 to 15: the ring is neither left empty by a side that says it sleeps nor full)
            burst = burst % 15 + 1;
            for _ in 0..burst.min(n - sent) {
                p.send(&[sent, !sent], &bell, u64::MAX).unwrap();
                sent += 1;
            }
            while got < sent {
                let mut r = [0u32; 2];
                c.recv(&mut r, &bell, u64::MAX).unwrap();
                assert_eq!(r, [got, !got]);
                got += 1;
            }
        }
        assert_eq!(bell.calls(), 0, "{kind:?}");
    }
}

#[test]
fn a_sleeper_is_rung_once() {
    for kind in KINDS {
        let s = shape(kind, 4);
        let m = Shm::of(s);
        let mut p = Producer::attach(&m, s).unwrap();
        let mut c = Consumer::attach(&m, s).unwrap();
        let (pb, cb) = (Count::default(), Count::default());
        assert!(c.announce(), "an empty ring: sleep");
        for i in 0..4 {
            p.try_send(&[i, 0], &pb).unwrap();
        }
        assert_eq!(pb.wakes.get(), 1, "{kind:?}: one doorbell for the sleep");
        assert_eq!(p.try_send(&[4, 0], &pb), Err(Error::Full));
        // a producer that sleeps for room: the deadline ends it, its flag stays, and the next receive rings once
        assert_eq!(p.send(&[4, 0], &pb, 5), Err(Error::TimedOut));
        assert_eq!(pb.waits.get(), 1);
        let mut r = [0; 2];
        for i in 0..4 {
            assert_eq!(c.try_recv(&mut r, &cb), Ok(true));
            assert_eq!(r[0], i);
        }
        assert_eq!(cb.wakes.get(), 1, "{kind:?}: one doorbell for room");
        assert_eq!(c.try_recv(&mut r, &cb), Ok(false));
        assert_eq!(c.recv(&mut r, &cb, 5), Err(Error::TimedOut));
        assert!(c.announce());
        c.awake();
        p.try_send(&[9, 9], &pb).unwrap();
        assert_eq!(pb.wakes.get(), 1, "{kind:?}: nobody sleeps");
        assert!(!c.announce(), "there is something to take");
    }
}

#[test]
fn a_doorbell_that_fails_is_said_and_rung_again() {
    let s = shape(Kind::Spsc, 4);
    let m = Shm::of(s);
    let mut p = Producer::attach(&m, s).unwrap();
    let c = Consumer::attach(&m, s).unwrap();
    let bell = Count::default();
    assert!(c.announce());
    bell.fail.set(true);
    assert_eq!(p.try_send(&[1, 1], &bell), Err(Error::Unrung(())));
    bell.fail.set(false);
    p.try_send(&[2, 2], &bell).unwrap();
    assert_eq!(bell.wakes.get(), 2);
}

/// A doorbell that wakes one sleeper.
struct One(Count);

impl Bell for One {
    type Error = ();
    const ONE_SLEEPER: bool = true;
    fn wake(&self, word: usize) -> Result<(), ()> {
        self.0.wake(word)
    }
    fn wait(&self, word: usize, seen: u32, deadline: u64) -> Result<Wait, ()> {
        self.0.wait(word, seen, deadline)
    }
}

#[test]
fn several_producers_cannot_sleep_behind_a_doorbell_that_wakes_one() {
    for (kind, want) in [(Kind::Spsc, Ok(())), (Kind::Mpsc, Err(Error::OneSleeper))] {
        let s = shape(kind, 2);
        let m = Shm::of(s);
        let mut p = Producer::attach(&m, s).unwrap();
        let bell = One(Count::default());
        assert_eq!(p.send(&[0, 0], &bell, 5), want, "{kind:?}");
        // (and a send that never sleeps is not refused)
        assert_eq!(p.try_send(&[1, 1], &bell), Ok(()));
    }
}

/// An empty ring whose indices stand at `start`.
fn start_at(s: Shape, kind: Kind, start: u32) -> Shm {
    let m = Shm::of(s);
    m.store(header::TAIL, start);
    m.store(header::HEAD, start);
    if kind == Kind::Mpsc {
        let cap = s.capacity();
        for i in 0..cap {
            let pos = start.wrapping_add(i);
            let at = header::SLOTS + (pos % cap) as usize * (s.words() + 1) * 4;
            m.store(at, pos);
        }
    }
    m
}

fn next(seed: &mut u64) -> u32 {
    *seed ^= *seed << 13;
    *seed ^= *seed >> 7;
    *seed ^= *seed << 17;
    (*seed >> 16) as u32
}

#[test]
fn the_ring_is_a_queue_across_the_wrap() {
    for kind in KINDS {
        for seed in 1..200u64 {
            let mut seed = seed.wrapping_mul(0x9e37_79b9_7f4a_7c15);
            let cap = 1 << (next(&mut seed) % 4 + u32::from(kind == Kind::Mpsc));
            let words = next(&mut seed) as usize % 3 + 1;
            let s = Shape::new(kind, cap, words).unwrap();
            let m = start_at(s, kind, u32::MAX - next(&mut seed) % 40);
            let mut p = Producer::attach(&m, s).unwrap();
            let mut c = Consumer::attach(&m, s).unwrap();
            let mut model: VecDeque<Vec<u32>> = VecDeque::new();
            let bell = Count::default();
            for _ in 0..300 {
                if next(&mut seed).is_multiple_of(2) {
                    let rec: Vec<u32> = (0..words).map(|_| next(&mut seed)).collect();
                    let full = model.len() == cap as usize;
                    assert_eq!(p.try_send(&rec, &bell) == Err(Error::Full), full);
                    if !full {
                        model.push_back(rec);
                    }
                } else {
                    let mut out = vec![0; words];
                    let got = c.try_recv(&mut out, &bell).unwrap();
                    assert_eq!(got.then_some(out), model.pop_front());
                }
                assert_eq!(c.is_empty(), model.is_empty());
            }
        }
    }
}

/// A peer that writes what it likes: every call returns (the region panics on an access outside it).
struct Hostile<'a> {
    m: &'a Shm,
    seed: Cell<u64>,
    left: Cell<u32>,
}

impl Hostile<'_> {
    fn scribble(&self) {
        let mut seed = self.seed.get();
        for _ in 0..3 {
            let off = next(&mut seed) as usize % self.m.bytes() / 4 * 4;
            let v = match next(&mut seed) % 4 {
                0 => next(&mut seed),
                1 => u32::MAX,
                _ => next(&mut seed) % 8,
            };
            self.m.store(off, v);
        }
        self.seed.set(seed);
    }
}

impl Bell for Hostile<'_> {
    type Error = ();
    fn wake(&self, _word: usize) -> Result<(), ()> {
        self.scribble();
        Ok(())
    }
    fn wait(&self, _word: usize, _seen: u32, _deadline: u64) -> Result<Wait, ()> {
        self.scribble();
        let left = self.left.get();
        self.left.set(left.saturating_sub(1));
        Ok(if left == 0 {
            Wait::TimedOut
        } else {
            Wait::Woken
        })
    }
}

#[test]
fn a_hostile_peer_breaks_nothing() {
    for kind in KINDS {
        let s = shape(kind, 4);
        for seed in 1..2000u64 {
            let m = Shm::of(s);
            let mut p = Producer::attach(&m, s).unwrap();
            let mut c = Consumer::attach(&m, s).unwrap();
            let h = Hostile {
                m: &m,
                seed: Cell::new(seed.wrapping_mul(0x2545_f491_4f6c_dd1d)),
                left: Cell::new(8),
            };
            for i in 0..50 {
                h.scribble();
                let mut out = [0; 2];
                let _ = p.try_send(&[i, i], &h);
                let _ = c.try_recv(&mut out, &h);
                h.left.set(8);
                let _ = p.send(&[i, i], &h, 1);
                h.left.set(8);
                let _ = c.recv(&mut out, &h, 1);
            }
        }
    }
}

#[test]
fn what_no_honest_peer_writes_is_a_violation() {
    let bell = Count::default();
    let mut out = [0; 2];

    let s = shape(Kind::Spsc, 4);
    let m = Shm::of(s);
    let mut c = Consumer::attach(&m, s).unwrap();
    m.store(header::TAIL, 5);
    assert_eq!(
        c.try_recv(&mut out, &bell),
        Err(Error::Violation(Violation::BadIndices))
    );
    let mut p = Producer::attach(&m, s).unwrap();
    m.store(header::HEAD, 6);
    assert_eq!(
        p.try_send(&[0, 0], &bell),
        Err(Error::Violation(Violation::BadIndices))
    );

    let s = shape(Kind::Mpsc, 4);
    let m = Shm::of(s);
    let mut p = Producer::attach(&m, s).unwrap();
    let mut c = Consumer::attach(&m, s).unwrap();
    m.store(header::SLOTS, 7);
    assert_eq!(
        c.try_recv(&mut out, &bell),
        Err(Error::Violation(Violation::BadSequence))
    );
    assert_eq!(
        p.try_send(&[0, 0], &bell),
        Err(Error::Violation(Violation::BadSequence))
    );

    // the header, checked at the attach: another shape, and a region too small for the one asked for
    let other = shape(Kind::Mpsc, 8);
    assert_eq!(
        Producer::attach(&m, other).err(),
        Some(Violation::BadHeader)
    );
    assert_eq!(
        Consumer::attach(&m, shape(Kind::Spsc, 4)).err(),
        Some(Violation::BadHeader)
    );
    assert_eq!(other.create(&m), Err(Violation::BadHeader));
    assert!(Shape::new(Kind::Spsc, 3, 1).is_none());
    assert!(Shape::new(Kind::Mpsc, 1, 1).is_none());
    assert!(Shape::new(Kind::Spsc, 1, 0).is_none());
}

/// A region in which the consumer takes a record between a producer's waiting flag and its second look.
struct RoomAtTheFlag {
    m: Shm,
    shape: Shape,
    armed: Cell<bool>,
}

impl Mem for RoomAtTheFlag {
    fn load(&self, off: usize) -> u32 {
        self.m.load(off)
    }
    fn store(&self, off: usize, v: u32) {
        self.m.store(off, v);
        if off == header::ROOM_WAITING && v == 1 && self.armed.replace(false) {
            let mut c = Consumer::attach(&self.m, self.shape).unwrap();
            // (its doorbell is the test's to watch: the flag is left as it is)
            self.m.store(off, 0);
            assert_eq!(c.try_recv(&mut [0; 2], &Count::default()), Ok(true));
            self.m.store(off, v);
        }
    }
    fn fence(&self) {
        self.m.fence()
    }
}

impl AtomicMem for RoomAtTheFlag {
    fn cas(&self, off: usize, old: u32, new: u32) -> bool {
        self.m.cas(off, old, new)
    }
    fn add(&self, off: usize, n: u32) {
        self.m.add(off, n)
    }
    fn bytes(&self) -> usize {
        self.m.bytes()
    }
}

/// Several producers share the room flag: one that finds room after all must leave it, or a producer asleep beside it is not rung.
#[test]
fn a_producer_of_several_leaves_the_flag_the_others_sleep_behind() {
    for (kind, left) in [(Kind::Spsc, 0), (Kind::Mpsc, 1)] {
        let s = shape(kind, 2);
        let m = RoomAtTheFlag {
            m: Shm::of(s),
            shape: s,
            armed: Cell::new(false),
        };
        let mut p = Producer::attach(&m, s).unwrap();
        let bell = Count::default();
        p.try_send(&[0, 0], &bell).unwrap();
        p.try_send(&[1, 1], &bell).unwrap();
        m.armed.set(true);
        p.send(&[2, 2], &bell, u64::MAX).unwrap();
        assert_eq!(m.load(header::ROOM_WAITING), left, "{kind:?}");
        assert_eq!(bell.waits.get(), 0, "it found room and did not sleep");
    }
}
