//! `kshared::ring` (`rt::ring`, SIO1) under loom and shuttle, with a model of the futex: no doorbell is lost (a lost one is a thread asleep for ever,
//! which both checkers report as a deadlock), no record is lost or duplicated, and a full ring holds its producer back.
//!   RUSTFLAGS="--cfg loom"    cargo test -p kshared --release --test ring_concurrency
//!   RUSTFLAGS="--cfg shuttle" cargo test -p kshared --release --test ring_concurrency
//! The negative controls, each of which must fail here: `--features fault-ring-flag-early` (the flag is read before the publish) and
//! `--features fault-ring-no-recheck` (the sleeper does not look again).
#![cfg(any(loom, shuttle))]

use kshared::ring::{AtomicMem, Bell, Consumer, Kind, Mem, Producer, Shape, Wait};
use kshared::sync::{fence, AtomicU32, Ordering};

#[cfg(loom)]
use loom::{
    sync::{Arc, Condvar, Mutex},
    thread,
};
#[cfg(shuttle)]
use shuttle::{
    sync::{Arc, Condvar, Mutex},
    thread,
};

struct Shm(Vec<AtomicU32>);

impl Mem for Shm {
    fn load(&self, off: usize) -> u32 {
        self.0[off / 4].load(Ordering::Acquire)
    }
    fn store(&self, off: usize, v: u32) {
        self.0[off / 4].store(v, Ordering::Release)
    }
    fn fence(&self) {
        fence(Ordering::SeqCst)
    }
}

impl AtomicMem for Shm {
    fn cas(&self, off: usize, old: u32, new: u32) -> bool {
        self.0[off / 4]
            .compare_exchange(old, new, Ordering::AcqRel, Ordering::Acquire)
            .is_ok()
    }
    fn add(&self, off: usize, n: u32) {
        self.0[off / 4].fetch_add(n, Ordering::AcqRel);
    }
    fn bytes(&self) -> usize {
        self.0.len() * 4
    }
}

struct World {
    mem: Shm,
    /// The model of an EDGE binding on a channel's user bit (`rt::ring::ChannelBell`, SKT9): a ring is an edge for the binding, which stays
    /// ready until a sleep takes it, and nothing lowers the bit. The binding is made before the ring is used.
    edge: [Mutex<bool>; 2],
    edge_ready: [Condvar; 2],
    /// The kernel's futex: the look at the word and the sleep are one step under the bucket's lock, which a wake takes.
    bucket: Mutex<()>,
    woken: Condvar,
}

/// A thread's doorbells.
struct Futex<'a>(&'a World);

impl Bell for Futex<'_> {
    type Error = ();
    fn wake(&self, _word: usize) -> Result<(), ()> {
        let _held = self.0.bucket.lock().unwrap();
        self.0.woken.notify_all();
        Ok(())
    }
    fn wait(&self, word: usize, seen: u32, _deadline: u64) -> Result<Wait, ()> {
        let held = self.0.bucket.lock().unwrap();
        if self.0.mem.load(word) == seen {
            drop(self.0.woken.wait(held).unwrap());
        }
        Ok(Wait::Woken)
    }
}

/// A side's doorbells as `ChannelBell`'s: side `me` (0 the producer, 1 the consumer) sleeps on its own binding and rings the other's. A ring is an edge
/// that stays ready until a sleep takes it, and nothing lowers the bit. One binding is one sleeper's (`Bell::ONE_SLEEPER`): one producer.
struct Edge<'a>(&'a World, usize);

impl Bell for Edge<'_> {
    type Error = ();
    const ONE_SLEEPER: bool = true;
    fn wake(&self, _word: usize) -> Result<(), ()> {
        let other = 1 - self.1;
        *self.0.edge[other].lock().unwrap() = true;
        self.0.edge_ready[other].notify_all();
        Ok(())
    }
    fn wait(&self, _word: usize, _seen: u32, _deadline: u64) -> Result<Wait, ()> {
        let mut ready = self.0.edge[self.1].lock().unwrap();
        while !*ready {
            ready = self.0.edge_ready[self.1].wait(ready).unwrap();
        }
        *ready = false;
        Ok(Wait::Woken)
    }
}

/// One producer for each entry of `each`, which sends that many records; the consumer takes them all and finds each once, each producer's in order.
fn exchange(kind: Kind, capacity: u32, each: &'static [u32], edge: bool) {
    let shape = Shape::new(kind, capacity, 1).unwrap();
    let mem = Shm((0..shape.bytes() / 4).map(|_| AtomicU32::new(0)).collect());
    shape.create(&mem).unwrap();
    let w = Arc::new(World {
        mem,
        bucket: Mutex::new(()),
        woken: Condvar::new(),
        edge: [Mutex::new(false), Mutex::new(false)],
        edge_ready: [Condvar::new(), Condvar::new()],
    });
    let sent: Vec<_> = (0u32..)
        .zip(each)
        .map(|(id, &n)| {
            let w = w.clone();
            thread::spawn(move || {
                let mut p = Producer::attach(&w.mem, shape).unwrap();
                for i in 0..n {
                    if edge {
                        p.send(&[id * 100 + i], &Edge(&w, 0), u64::MAX).unwrap();
                    } else {
                        p.send(&[id * 100 + i], &Futex(&w), u64::MAX).unwrap();
                    }
                }
            })
        })
        .collect();
    let mut c = Consumer::attach(&w.mem, shape).unwrap();
    let mut next = vec![0; each.len()];
    for _ in 0..each.iter().sum() {
        let mut r = [0];
        if edge {
            c.recv(&mut r, &Edge(&w, 1), u64::MAX).unwrap();
        } else {
            c.recv(&mut r, &Futex(&w), u64::MAX).unwrap();
        }
        let (id, i) = (r[0] / 100, r[0] % 100);
        assert_eq!(i, next[id as usize], "lost, doubled or out of order");
        next[id as usize] += 1;
    }
    for t in sent {
        t.join().unwrap();
    }
    assert!(c.is_empty());
}

fn explore(kind: Kind, capacity: u32, each: &'static [u32], preemptions: usize) {
    explore_with(kind, capacity, each, preemptions, false)
}

fn explore_with(kind: Kind, capacity: u32, each: &'static [u32], preemptions: usize, edge: bool) {
    #[cfg(loom)]
    {
        let mut b = loom::model::Builder::new();
        // (a bound: the unbounded search does not end in a CI job's time)
        b.preemption_bound = Some(preemptions);
        b.check(move || exchange(kind, capacity, each, edge));
    }
    #[cfg(shuttle)]
    {
        let _ = preemptions;
        shuttle::check_random(move || exchange(kind, capacity, each, edge), 5000);
    }
}

#[test]
fn a_producer_and_a_consumer_lose_no_doorbell() {
    explore(Kind::Spsc, 2, &[2], 3);
}

/// A ring of one record: every send but the first waits for room, and every receive but the last for data.
#[test]
fn a_full_ring_holds_the_producer_back() {
    explore(Kind::Spsc, 1, &[3], 3);
}

#[test]
fn two_producers_share_a_ring() {
    explore(Kind::Mpsc, 2, &[1, 1], 3);
}

/// Both producers may find the ring full: the consumer's ring of the room doorbell must reach each.
#[test]
fn two_producers_wait_for_room() {
    explore(Kind::Mpsc, 2, &[2, 2], 2);
}

/// SKT9: the same, with the doorbell as `ChannelBell`'s edge on the sleeper's own binding (a ring is an edge that nothing lowers).
#[test]
fn a_producer_and_a_consumer_lose_no_edge() {
    explore_with(Kind::Spsc, 2, &[2], 3, true);
}

#[test]
fn a_full_ring_holds_the_producer_back_with_edges() {
    explore_with(Kind::Spsc, 1, &[3], 3, true);
}
