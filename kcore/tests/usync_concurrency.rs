//! T287 (T222) and LSC3: the user libraries' protocols (`kcore::usync`: the semaphore, mutex and condition variable `rt::sync`
//! runs over the kernel's futex, and the C library's read-write lock) lose no wake, over a model futex built on the kernel's own futex table (`kcore::futex::Futexes`: compare and enqueue under one lock, a
//! wake dequeues, a timeout `leave_node`s a sleeper still in the table; each sleeper is its thread's own `FutexNode`, made before the model's threads run, NR10). An independent oracle for the user half of T222's question
//! ("two posts, two taken: got 1": a late sleeper or a lost wake); the kernel half is `futex_concurrency.rs`.
//!
//! The properties: with no deadline every taker owed a permit gets one (a lost wake leaves a taker asleep forever, which loom and
//! shuttle report as a deadlock); with deadlines that pass at any moment, no permit is lost or made (takes plus what is left equal the
//! posts), and a taker whose deadline passes after a post still takes it (its last look after a timeout).
//! Run with
//!   RUSTFLAGS="--cfg loom"    cargo test -p kcore --release --test usync_concurrency
//!   RUSTFLAGS="--cfg shuttle" cargo test -p kcore --release --test usync_concurrency
//! (`make os-test` does both). Without either cfg this file is empty.
#![cfg(any(loom, shuttle))]

use kcore::futex::{Arena, FutexNode, Futexes, ALL_BITS};
use kcore::sync::{AtomicBool, AtomicU32, AtomicU64, AtomicUsize, Ordering};
use kcore::usync::{self, Futex, RequeueFutex, RwError, RwFutex, Took, Wait};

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

/// The futex of a word of one process: its address.
fn key(word: *const u8) -> (u64, u64) {
    (1, word as u64)
}

fn key32(word: &AtomicU32) -> (u64, u64) {
    key((word as *const AtomicU32).cast())
}

/// The kernel's futex, modelled: the table under one lock (the bucket lock), sleepers parked on a condition variable until a wake or a
/// timeout has taken them out of the table.
struct Model {
    table: Mutex<Futexes>,
    /// The nodes of the threads that sleep (NR10): each taker's, and the poster's (the test's main thread, who can wait for a mutex; it is one thread, so one node).
    arena: Arena,
    cv: Condvar,
    /// The mutex words of the condition variable's cases.
    mutexes: [AtomicU32; 2],
    /// Who has slept on a condition variable's sequence word, oldest first, with the mutex it waits with (`Taker::mutex`): what a
    /// requeue is checked against.
    on_seq: Mutex<Vec<(u64, usize)>>,
    /// The requeue is asked to move none (a short count, which a caller of `requeue` must meet: it may report fewer than it was asked to move).
    no_room: AtomicBool,
}

/// One taker's view of the model futex: its sleeper id, and its deadline (`passed`: the timer has fired; set by a timer thread at any
/// moment the checker picks, or never).
struct Taker {
    m: Arc<Model>,
    who: u64,
    passed: Arc<AtomicBool>,
    timed_out: AtomicBool,
    /// The sleep it is in has a deadline: only such a one can time out.
    timed: AtomicBool,
    /// The address of the mutex this thread waits on a condition variable with (0: it does not).
    mutex: AtomicUsize,
}

impl Taker {
    /// This thread's own node.
    fn node(&self) -> &'static FutexNode {
        self.m.arena.get(self.who).expect("a taker has a node")
    }
}

impl Futex for Taker {
    fn wait(&self, word: &AtomicU32, expected: u32, deadline: u64) -> Wait {
        let mut t = self.m.table.lock().unwrap();
        if word.load(Ordering::SeqCst) != expected {
            return Wait::Differed;
        }
        if deadline != u64::MAX && self.passed.load(Ordering::SeqCst) {
            return Wait::TimedOut; // (a deadline already past: the kernel does not sleep)
        }
        self.timed.store(deadline != u64::MAX, Ordering::SeqCst);
        t.enqueue(&self.m.arena, key32(word).into(), ALL_BITS, self.node());
        let mutex = self.mutex.load(Ordering::SeqCst);
        if mutex != 0 && !self.m.mutexes.iter().any(|w| core::ptr::eq(w, word)) {
            let mut on_seq = self.m.on_seq.lock().unwrap();
            on_seq.retain(|&(who, _)| who != self.who);
            on_seq.push((self.who, mutex));
        }
        while self.node().is_queued() {
            t = self.m.cv.wait(t).unwrap();
        }
        if self.timed_out.swap(false, Ordering::SeqCst) {
            Wait::TimedOut
        } else {
            Wait::Woken
        }
    }
    fn wake(&self, word: &AtomicU32, count: u32) -> usize {
        let n = self
            .m
            .table
            .lock()
            .unwrap()
            .wake(&self.m.arena, key32(word).into(), u64::from(count))
            .len();
        self.m.cv.notify_all();
        n
    }
    fn expired(&self, deadline: u64) -> bool {
        deadline != u64::MAX && self.passed.load(Ordering::SeqCst)
    }
}

impl RequeueFutex for Taker {
    fn requeue(&self, from: &AtomicU32, to: usize, expected: u32) -> Option<usize> {
        let mut t = self.m.table.lock().unwrap();
        if from.load(Ordering::SeqCst) != expected {
            return None;
        }
        // one is woken and the rest move: none of those may wait with another mutex than the one they are moved onto, where
        // nothing would wake them
        let asleep: Vec<(u64, usize)> = self
            .m
            .on_seq
            .lock()
            .unwrap()
            .iter()
            .filter(|(who, _)| self.m.arena.get(*who).is_some_and(|n| n.is_queued()))
            .copied()
            .collect();
        for (who, mutex) in asleep.iter().skip(1) {
            assert_eq!(
                *mutex, to,
                "waiter {who} is moved onto another waiter's mutex"
            );
        }
        let keys = (key32(from).into(), key(to as *const u8).into());
        // (a requeue that is asked to move none wakes one and moves nothing more, and still succeeds: the broadcast must meet the short count)
        let room = if self.m.no_room.load(Ordering::SeqCst) {
            0
        } else {
            u64::MAX
        };
        let (woken, moved) =
            Futexes::requeue(&mut t, None, &self.m.arena, keys, (1, room), &mut |_| {});
        drop(t);
        self.m.cv.notify_all();
        Some(woken + moved)
    }
}

impl RwFutex for Taker {
    fn rw_wait(&self, word: &AtomicU64, expected: u32, deadline: u64, bits: u32) -> Wait {
        let mut t = self.m.table.lock().unwrap();
        if word.load(Ordering::SeqCst) as u32 != expected {
            return Wait::Differed;
        }
        if deadline != u64::MAX && self.passed.load(Ordering::SeqCst) {
            return Wait::TimedOut;
        }
        let k = key((word as *const AtomicU64).cast());
        self.timed.store(deadline != u64::MAX, Ordering::SeqCst);
        t.enqueue(&self.m.arena, k.into(), bits, self.node());
        while self.node().is_queued() {
            t = self.m.cv.wait(t).unwrap();
        }
        if self.timed_out.swap(false, Ordering::SeqCst) {
            Wait::TimedOut
        } else {
            Wait::Woken
        }
    }
    fn rw_wake(&self, word: *const AtomicU64, count: u32, bits: u32) {
        self.m.table.lock().unwrap().wake_masked(
            &self.m.arena,
            key(word.cast()).into(),
            u64::from(count),
            bits,
        );
        self.m.cv.notify_all();
    }
}

/// The poster's handle (it never waits).
fn poster(m: &Arc<Model>) -> Taker {
    Taker {
        m: m.clone(),
        who: 0,
        passed: Arc::new(AtomicBool::new(false)),
        timed_out: AtomicBool::new(false),
        timed: AtomicBool::new(false),
        mutex: AtomicUsize::new(0),
    }
}

fn taker(m: &Arc<Model>, who: u64) -> Arc<Taker> {
    Arc::new(Taker {
        m: m.clone(),
        who,
        passed: Arc::new(AtomicBool::new(false)),
        timed_out: AtomicBool::new(false),
        timed: AtomicBool::new(false),
        mutex: AtomicUsize::new(0),
    })
}

/// The timer of `t`'s deadline: the deadline passes, and a sleeper still in the table is taken out with TIMED_OUT (`forget`).
fn fire(t: &Taker) {
    let mut table = t.m.table.lock().unwrap();
    t.passed.store(true, Ordering::SeqCst);
    if t.timed.load(Ordering::SeqCst) && table.leave_node(&t.m.arena, t.node()) {
        t.timed_out.store(true, Ordering::SeqCst);
    }
    drop(table);
    t.m.cv.notify_all();
}

fn model() -> Arc<Model> {
    Arc::new(Model {
        table: Mutex::new(Futexes::new()),
        arena: Arena::of(0..=8),
        cv: Condvar::new(),
        mutexes: [AtomicU32::new(0), AtomicU32::new(0)],
        on_seq: Mutex::new(Vec::new()),
        no_room: AtomicBool::new(false),
    })
}

/// One sleeper, one post: the sleeper takes it (a lost wake leaves it asleep: a deadlock).
fn a_post_wakes_a_sleeper() {
    let m = model();
    let count = Arc::new(AtomicU32::new(0));
    let t = taker(&m, 1);
    let (c2, t2) = (count.clone(), t.clone());
    let h = thread::spawn(move || usync::wait_until(&c2, u64::MAX, &*t2));
    usync::post(&count, &poster(&m));
    assert!(h.join().unwrap().is_some(), "the sleeper took the post");
    assert_eq!(count.load(Ordering::SeqCst), 0);
}

/// T222's shape: two sleepers, two posts from one thread (back to back, so the second comes before the first woken taker has taken
/// its permit): both take one and none is left.
fn two_posts_release_two_sleepers() {
    let m = model();
    let count = Arc::new(AtomicU32::new(0));
    let hs: Vec<_> = [1u64, 2]
        .into_iter()
        .map(|who| {
            let (c, t) = (count.clone(), taker(&m, who));
            thread::spawn(move || usync::wait_until(&c, u64::MAX, &*t))
        })
        .collect();
    let p = poster(&m);
    usync::post(&count, &p);
    usync::post(&count, &p);
    for h in hs {
        assert!(
            h.join().unwrap().is_some(),
            "every sleeper owed a permit took one"
        );
    }
    assert_eq!(count.load(Ordering::SeqCst), 0, "two posts, two taken");
}

/// A deadline that passes at any moment races the post: the permit is taken by the taker or left in the count, never lost or made, and
/// a taker that gave up saw none (it looks once more after a timeout).
fn a_deadline_races_a_post() {
    let m = model();
    let count = Arc::new(AtomicU32::new(0));
    let t = taker(&m, 1);
    let (c2, t2) = (count.clone(), t.clone());
    let h = thread::spawn(move || usync::wait_until(&c2, 1_000, &*t2));
    let t3 = t.clone();
    let timer = thread::spawn(move || fire(&t3));
    usync::post(&count, &poster(&m));
    let took = h.join().unwrap();
    timer.join().unwrap();
    let left = count.load(Ordering::SeqCst);
    assert_eq!(
        u32::from(took.is_some()) + left,
        1,
        "the one permit is taken or left: {took:?}, {left} left"
    );
    assert!(
        !m.arena.get(1).unwrap().is_queued(),
        "the taker left the table"
    );
}

/// The post comes first, then the deadline passes at any moment: the taker must end with the permit, whether a wake, a changed word or
/// its one last look after the timeout gave it (a taker that gave up with the permit there would leave it behind).
fn a_deadline_after_a_post_still_takes_it() {
    let m = model();
    let count = Arc::new(AtomicU32::new(0));
    let t = taker(&m, 1);
    let (c2, t2) = (count.clone(), t.clone());
    let h = thread::spawn(move || usync::wait_until(&c2, 1_000, &*t2));
    usync::post(&count, &poster(&m));
    let t3 = t.clone();
    let timer = thread::spawn(move || fire(&t3));
    let took = h.join().unwrap();
    timer.join().unwrap();
    assert!(
        took.is_some(),
        "the permit was posted before the deadline passed: {took:?}"
    );
    assert_eq!(count.load(Ordering::SeqCst), 0);
}

/// Two takers with deadlines, two posts: whatever the deadlines do, takes plus what is left is two; a taker that took after its
/// deadline passed says so (`AfterTimeout`), which the suite's test counts as a lost wake only when every post came long before it.
fn deadlines_and_posts_conserve_permits() {
    let m = model();
    let count = Arc::new(AtomicU32::new(0));
    let ts = [taker(&m, 1), taker(&m, 2)];
    let hs: Vec<_> = ts
        .iter()
        .map(|t| {
            let (c, t) = (count.clone(), t.clone());
            thread::spawn(move || usync::wait_until(&c, 1_000, &*t))
        })
        .collect();
    let t1 = ts[0].clone();
    let timer = thread::spawn(move || fire(&t1));
    let p = poster(&m);
    usync::post(&count, &p);
    usync::post(&count, &p);
    let took: Vec<Option<Took>> = hs.into_iter().map(|h| h.join().unwrap()).collect();
    timer.join().unwrap();
    let taken = took.iter().filter(|t| t.is_some()).count() as u32;
    assert_eq!(
        taken + count.load(Ordering::SeqCst),
        2,
        "permits conserved: {took:?}"
    );
    // the second taker's deadline never passes: it must have taken one
    assert!(
        took[1].is_some(),
        "a taker with no deadline passing took a permit: {took:?}"
    );
    assert_ne!(
        took[1],
        Some(Took::AfterTimeout),
        "only a passed deadline reports a timeout"
    );
}

// ---- the condition variable ----

struct Cv {
    seq: AtomicU32,
    waiters: AtomicU32,
    bound: AtomicUsize,
    /// What each waiter waits for, each changed under its mutex.
    ready: [AtomicBool; 2],
}

fn cv() -> Arc<Cv> {
    Arc::new(Cv {
        seq: AtomicU32::new(0),
        waiters: AtomicU32::new(0),
        bound: AtomicUsize::new(0),
        ready: [AtomicBool::new(false), AtomicBool::new(false)],
    })
}

/// A thread that waits, with mutex `mutex`, until `ready[what]`: `rt::sync::Condvar::wait` (which is `usync::cond_wait`) in a loop.
fn cond_waiter(
    m: &Arc<Model>,
    c: &Arc<Cv>,
    who: u64,
    mutex: usize,
    what: usize,
) -> thread::JoinHandle<()> {
    let (t, c) = (taker(m, who), c.clone());
    thread::spawn(move || {
        let word = &t.m.mutexes[mutex];
        assert!(usync::lock_until(word, u64::MAX, &*t));
        t.mutex
            .store(word as *const AtomicU32 as usize, Ordering::SeqCst);
        while !c.ready[what].load(Ordering::Relaxed) {
            usync::cond_wait(&c.seq, &c.waiters, &c.bound, word, u64::MAX, &*t);
        }
        usync::unlock(word, &*t);
    })
}

/// Make `ready[what]` true under mutex `mutex`.
fn make_ready(m: &Arc<Model>, c: &Arc<Cv>, mutex: usize, what: usize) {
    let p = poster(m);
    let word = &m.mutexes[mutex];
    assert!(usync::lock_until(word, u64::MAX, &p));
    c.ready[what].store(true, Ordering::Relaxed);
    usync::unlock(word, &p);
}

fn a_notify_one_wakes_a_waiter() {
    let (m, c) = (model(), cv());
    let h = cond_waiter(&m, &c, 1, 0, 0);
    make_ready(&m, &c, 0, 0);
    usync::notify_one(&c.seq, &c.waiters, &poster(&m));
    h.join().unwrap();
    assert_eq!(c.waiters.load(Ordering::SeqCst), 0);
}

/// Two waiters and a broadcast, made holding the mutex or after letting go of it: both finish (one woken, one moved onto the
/// mutex's word, woken by the first one's unlock), and the mutex is free.
fn a_broadcast_wakes_both(holding: bool) {
    let (m, c) = (model(), cv());
    let hs = [cond_waiter(&m, &c, 1, 0, 0), cond_waiter(&m, &c, 2, 0, 0)];
    let p = poster(&m);
    let word = &m.mutexes[0];
    assert!(usync::lock_until(word, u64::MAX, &p));
    c.ready[0].store(true, Ordering::Relaxed);
    if holding {
        usync::notify_all(&c.seq, &c.waiters, &c.bound, &p);
        usync::unlock(word, &p);
    } else {
        usync::unlock(word, &p);
        usync::notify_all(&c.seq, &c.waiters, &c.bound, &p);
    }
    for h in hs {
        h.join().unwrap();
    }
    assert_eq!(word.load(Ordering::SeqCst), 0, "the mutex is free");
}

fn a_broadcast_holding_the_mutex_wakes_both() {
    a_broadcast_wakes_both(true);
}

fn a_broadcast_after_the_unlock_wakes_both() {
    a_broadcast_wakes_both(false);
}

/// The requeue moves none (a short count): it wakes one, moves none and reports success. The broadcast must see the short count and wake the
/// rest.
fn a_broadcast_whose_requeue_runs_short_wakes_everyone() {
    let (m, c) = (model(), cv());
    m.no_room.store(true, Ordering::SeqCst);
    let hs = [cond_waiter(&m, &c, 1, 0, 0), cond_waiter(&m, &c, 2, 0, 0)];
    make_ready(&m, &c, 0, 0);
    usync::notify_all(&c.seq, &c.waiters, &c.bound, &poster(&m));
    for h in hs {
        h.join().unwrap();
    }
}

/// A deadline that passes at any moment, also after the waiter has been moved onto the mutex's word, races a broadcast to two
/// waiters: both finish and the mutex ends free.
fn a_timed_waiter_races_a_broadcast() {
    let (m, c) = (model(), cv());
    let timed = taker(&m, 1);
    let (t2, c2) = (timed.clone(), c.clone());
    let a = thread::spawn(move || {
        let word = &t2.m.mutexes[0];
        t2.mutex
            .store(word as *const AtomicU32 as usize, Ordering::SeqCst);
        assert!(usync::lock_until(word, u64::MAX, &*t2));
        while !c2.ready[0].load(Ordering::Relaxed) {
            if usync::cond_wait(&c2.seq, &c2.waiters, &c2.bound, word, 1_000, &*t2) {
                break;
            }
        }
        usync::unlock(word, &*t2);
    });
    let b = cond_waiter(&m, &c, 2, 0, 0);
    let timer = thread::spawn(move || fire(&timed));
    make_ready(&m, &c, 0, 0);
    usync::notify_all(&c.seq, &c.waiters, &c.bound, &poster(&m));
    a.join().unwrap();
    b.join().unwrap();
    timer.join().unwrap();
    assert_eq!(m.mutexes[0].load(Ordering::SeqCst), 0, "the mutex is free");
}

/// A second mutex arrives on the condition variable while a broadcast to the first one's waiter is under way: that waiter must not
/// be moved onto the first mutex's word, which nothing would wake it from.
fn a_second_mutex_is_never_moved_onto_the_first() {
    let (m, c) = (model(), cv());
    let a = cond_waiter(&m, &c, 1, 0, 0);
    let b = cond_waiter(&m, &c, 2, 1, 1);
    make_ready(&m, &c, 0, 0);
    usync::notify_all(&c.seq, &c.waiters, &c.bound, &poster(&m));
    a.join().unwrap();
    make_ready(&m, &c, 1, 1);
    usync::notify_one(&c.seq, &c.waiters, &poster(&m));
    b.join().unwrap();
}

// ---- the read-write lock ----

struct Rw {
    word: AtomicU64,
    /// Who is inside: a reader adds 1, a writer 1000.
    inside: AtomicU32,
}

fn rw() -> Arc<Rw> {
    Arc::new(Rw {
        word: AtomicU64::new(0),
        inside: AtomicU32::new(0),
    })
}

fn enter(l: &Rw, weight: u32) {
    let before = l.inside.fetch_add(weight, Ordering::SeqCst);
    assert!(
        if weight == 1 {
            before < 1000
        } else {
            before == 0
        },
        "exclusion: {before} inside as {weight} enters"
    );
}

fn leave(l: &Rw, weight: u32, prefer_readers: bool, t: &Taker) {
    l.inside.fetch_sub(weight, Ordering::SeqCst);
    assert!(usync::rw_unlock(&l.word, prefer_readers, t));
}

fn read_once(l: &Rw, prefer_readers: bool, deadline: u64, t: &Taker) -> Result<(), RwError> {
    usync::rw_read(&l.word, prefer_readers, Some(deadline), t)?;
    enter(l, 1);
    leave(l, 1, prefer_readers, t);
    Ok(())
}

fn write_once(l: &Rw, prefer_readers: bool, deadline: u64, t: &Taker) -> Result<(), RwError> {
    usync::rw_write(&l.word, Some(deadline), t)?;
    enter(l, 1000);
    leave(l, 1000, prefer_readers, t);
    Ok(())
}

fn spawn_rw(
    m: &Arc<Model>,
    l: &Arc<Rw>,
    who: u64,
    f: impl FnOnce(&Rw, &Taker) + Send + 'static,
) -> thread::JoinHandle<()> {
    let (t, l) = (taker(m, who), l.clone());
    thread::spawn(move || f(&l, &t))
}

/// A lock read-held with a writer waiting: a new reader is refused when writers are preferred, and let in when readers are.
fn a_waiting_writer_is_preferred() {
    let (m, l) = (model(), rw());
    let p = poster(&m);
    let held = 1 | u64::from(usync::RW_WRITER_WAITS) | (1 << 48);
    l.word.store(held, Ordering::SeqCst);
    assert_eq!(usync::rw_read(&l.word, false, None, &p), Err(RwError::Busy));
    assert_eq!(l.word.load(Ordering::SeqCst), held);
    assert_eq!(usync::rw_read(&l.word, true, None, &p), Ok(()));
    assert_eq!(l.word.load(Ordering::SeqCst), held + 1);
}

/// Everybody finishes (a lost wake is a deadlock), nobody is inside with a writer, and the word ends at zero.
fn a_reader_and_two_writers(prefer_readers: bool) {
    let (m, l) = (model(), rw());
    let hs = [
        spawn_rw(&m, &l, 1, move |l, t| {
            write_once(l, prefer_readers, u64::MAX, t).unwrap()
        }),
        spawn_rw(&m, &l, 2, move |l, t| {
            read_once(l, prefer_readers, u64::MAX, t).unwrap()
        }),
    ];
    write_once(&l, prefer_readers, u64::MAX, &poster(&m)).unwrap();
    for h in hs {
        h.join().unwrap();
    }
    assert_eq!(l.word.load(Ordering::SeqCst), 0);
}

fn writers_and_a_reader_preferring_writers() {
    a_reader_and_two_writers(false);
}

fn writers_and_a_reader_preferring_readers() {
    a_reader_and_two_writers(true);
}

/// A writer that gives up must let in the reader it held back, while the first reader still holds the lock.
fn a_writer_that_gives_up_lets_readers_in() {
    let (m, l) = (model(), rw());
    let p = poster(&m);
    usync::rw_read(&l.word, false, Some(u64::MAX), &p).unwrap();
    let writer = taker(&m, 1);
    let (w2, l2) = (writer.clone(), l.clone());
    let w = thread::spawn(move || usync::rw_write(&l2.word, Some(1_000), &*w2));
    let r = spawn_rw(&m, &l, 2, |l, t| read_once(l, false, u64::MAX, t).unwrap());
    let timer = thread::spawn(move || fire(&writer));
    r.join().unwrap();
    assert_eq!(w.join().unwrap(), Err(RwError::TimedOut));
    timer.join().unwrap();
    assert!(usync::rw_unlock(&l.word, false, &p));
    assert_eq!(l.word.load(Ordering::SeqCst), 0);
}

/// Preferring readers, a writer's unlock wakes the readers in place of a waiting writer: a reader that then gives up must pass
/// the wake on.
fn a_reader_that_gives_up_leaves_the_writer_its_wake() {
    let (m, l) = (model(), rw());
    let p = poster(&m);
    usync::rw_write(&l.word, Some(u64::MAX), &p).unwrap();
    let reader = taker(&m, 1);
    let (r2, l2) = (reader.clone(), l.clone());
    let r = thread::spawn(move || {
        if usync::rw_read(&l2.word, true, Some(1_000), &*r2).is_ok() {
            assert!(usync::rw_unlock(&l2.word, true, &*r2));
        }
    });
    let w = spawn_rw(&m, &l, 2, |l, t| write_once(l, true, u64::MAX, t).unwrap());
    let timer = thread::spawn(move || fire(&reader));
    assert!(usync::rw_unlock(&l.word, true, &p));
    r.join().unwrap();
    w.join().unwrap();
    timer.join().unwrap();
    assert_eq!(l.word.load(Ordering::SeqCst), 0);
}

#[cfg(loom)]
fn bounded(preemptions: usize) -> loom::model::Builder {
    let mut b = loom::model::Builder::new();
    b.preemption_bound = Some(preemptions);
    b
}

#[cfg(loom)]
#[test]
fn loom_a_post_wakes_a_sleeper() {
    loom::model(a_post_wakes_a_sleeper);
}
#[cfg(loom)]
#[test]
fn loom_two_posts_release_two_sleepers() {
    // (three threads over a condition variable: bounded, as the other three-thread models here are)
    bounded(3).check(two_posts_release_two_sleepers);
}
#[cfg(loom)]
#[test]
fn loom_a_deadline_races_a_post() {
    loom::model(a_deadline_races_a_post);
}
#[cfg(loom)]
#[test]
fn loom_a_deadline_after_a_post_still_takes_it() {
    loom::model(a_deadline_after_a_post_still_takes_it);
}
#[cfg(loom)]
#[test]
fn loom_deadlines_and_posts_conserve_permits() {
    bounded(2).check(deadlines_and_posts_conserve_permits);
}

#[cfg(loom)]
#[test]
fn loom_a_notify_one_wakes_a_waiter() {
    loom::model(a_notify_one_wakes_a_waiter);
}
#[cfg(loom)]
#[test]
fn loom_a_broadcast_holding_the_mutex_wakes_both() {
    bounded(3).check(a_broadcast_holding_the_mutex_wakes_both);
}
#[cfg(loom)]
#[test]
fn loom_a_broadcast_after_the_unlock_wakes_both() {
    bounded(3).check(a_broadcast_after_the_unlock_wakes_both);
}
#[cfg(loom)]
#[test]
fn loom_a_broadcast_whose_requeue_runs_short_wakes_everyone() {
    bounded(3).check(a_broadcast_whose_requeue_runs_short_wakes_everyone);
}
#[cfg(loom)]
#[test]
fn loom_a_timed_waiter_races_a_broadcast() {
    bounded(2).check(a_timed_waiter_races_a_broadcast);
}
#[cfg(loom)]
#[test]
fn loom_a_second_mutex_is_never_moved_onto_the_first() {
    bounded(2).check(a_second_mutex_is_never_moved_onto_the_first);
}
#[cfg(loom)]
#[test]
fn loom_a_waiting_writer_is_preferred() {
    loom::model(a_waiting_writer_is_preferred);
}
#[cfg(loom)]
#[test]
fn loom_writers_and_a_reader_preferring_writers() {
    bounded(3).check(writers_and_a_reader_preferring_writers);
}
#[cfg(loom)]
#[test]
fn loom_writers_and_a_reader_preferring_readers() {
    bounded(3).check(writers_and_a_reader_preferring_readers);
}
#[cfg(loom)]
#[test]
fn loom_a_writer_that_gives_up_lets_readers_in() {
    bounded(3).check(a_writer_that_gives_up_lets_readers_in);
}
#[cfg(loom)]
#[test]
fn loom_a_reader_that_gives_up_leaves_the_writer_its_wake() {
    bounded(3).check(a_reader_that_gives_up_leaves_the_writer_its_wake);
}

#[cfg(shuttle)]
const ITERS: usize = 20_000;
#[cfg(shuttle)]
#[test]
fn shuttle_a_post_wakes_a_sleeper() {
    shuttle::check_random(a_post_wakes_a_sleeper, ITERS);
    shuttle::check_pct(a_post_wakes_a_sleeper, ITERS, 3);
}
#[cfg(shuttle)]
#[test]
fn shuttle_two_posts_release_two_sleepers() {
    shuttle::check_random(two_posts_release_two_sleepers, ITERS);
    shuttle::check_pct(two_posts_release_two_sleepers, ITERS, 3);
}
#[cfg(shuttle)]
#[test]
fn shuttle_a_deadline_races_a_post() {
    shuttle::check_random(a_deadline_races_a_post, ITERS);
    shuttle::check_pct(a_deadline_races_a_post, ITERS, 3);
}
#[cfg(shuttle)]
#[test]
fn shuttle_a_deadline_after_a_post_still_takes_it() {
    shuttle::check_random(a_deadline_after_a_post_still_takes_it, ITERS);
    shuttle::check_pct(a_deadline_after_a_post_still_takes_it, ITERS, 3);
}
#[cfg(shuttle)]
#[test]
fn shuttle_deadlines_and_posts_conserve_permits() {
    shuttle::check_random(deadlines_and_posts_conserve_permits, ITERS);
    shuttle::check_pct(deadlines_and_posts_conserve_permits, ITERS, 3);
}
#[cfg(shuttle)]
#[test]
fn shuttle_a_notify_one_wakes_a_waiter() {
    shuttle::check_random(a_notify_one_wakes_a_waiter, ITERS);
    shuttle::check_pct(a_notify_one_wakes_a_waiter, ITERS, 3);
}
#[cfg(shuttle)]
#[test]
fn shuttle_a_broadcast_holding_the_mutex_wakes_both() {
    shuttle::check_random(a_broadcast_holding_the_mutex_wakes_both, ITERS);
    shuttle::check_pct(a_broadcast_holding_the_mutex_wakes_both, ITERS, 3);
}
#[cfg(shuttle)]
#[test]
fn shuttle_a_broadcast_after_the_unlock_wakes_both() {
    shuttle::check_random(a_broadcast_after_the_unlock_wakes_both, ITERS);
    shuttle::check_pct(a_broadcast_after_the_unlock_wakes_both, ITERS, 3);
}
#[cfg(shuttle)]
#[test]
fn shuttle_a_broadcast_whose_requeue_runs_short_wakes_everyone() {
    shuttle::check_random(a_broadcast_whose_requeue_runs_short_wakes_everyone, ITERS);
    shuttle::check_pct(
        a_broadcast_whose_requeue_runs_short_wakes_everyone,
        ITERS,
        3,
    );
}
#[cfg(shuttle)]
#[test]
fn shuttle_a_timed_waiter_races_a_broadcast() {
    shuttle::check_random(a_timed_waiter_races_a_broadcast, ITERS);
    shuttle::check_pct(a_timed_waiter_races_a_broadcast, ITERS, 3);
}
#[cfg(shuttle)]
#[test]
fn shuttle_a_second_mutex_is_never_moved_onto_the_first() {
    shuttle::check_random(a_second_mutex_is_never_moved_onto_the_first, ITERS);
    shuttle::check_pct(a_second_mutex_is_never_moved_onto_the_first, ITERS, 3);
}
#[cfg(shuttle)]
#[test]
fn shuttle_a_waiting_writer_is_preferred() {
    shuttle::check_random(a_waiting_writer_is_preferred, 1);
}
#[cfg(shuttle)]
#[test]
fn shuttle_writers_and_a_reader_preferring_writers() {
    shuttle::check_random(writers_and_a_reader_preferring_writers, ITERS);
    shuttle::check_pct(writers_and_a_reader_preferring_writers, ITERS, 3);
}
#[cfg(shuttle)]
#[test]
fn shuttle_writers_and_a_reader_preferring_readers() {
    shuttle::check_random(writers_and_a_reader_preferring_readers, ITERS);
    shuttle::check_pct(writers_and_a_reader_preferring_readers, ITERS, 3);
}
#[cfg(shuttle)]
#[test]
fn shuttle_a_writer_that_gives_up_lets_readers_in() {
    shuttle::check_random(a_writer_that_gives_up_lets_readers_in, ITERS);
    shuttle::check_pct(a_writer_that_gives_up_lets_readers_in, ITERS, 3);
}
#[cfg(shuttle)]
#[test]
fn shuttle_a_reader_that_gives_up_leaves_the_writer_its_wake() {
    shuttle::check_random(a_reader_that_gives_up_leaves_the_writer_its_wake, ITERS);
    shuttle::check_pct(a_reader_that_gives_up_leaves_the_writer_its_wake, ITERS, 3);
}
