//! SFU3 (B2, B3): the end of a sleeper and the end of a process are not lengthened by requeues that have nothing to do with them, and a search makes its sets
//! once. The old searches went round again whenever the table's one requeue epoch had moved, so on a machine that never stopped requeueing (other
//! processes' sleepers, on shared futexes) a teardown could repeat its pass for ever. A search now repeats only when a sleeper was moved **into a bucket it
//! looked at** (`Futexes::arrived`), and the end of a process only when a sleeper of **its own** was moved (`ProcIndex::moves`).
//!
//! The traffic is made by a hook of the table's locks: before every bucket lock the searching call takes, a requeue of other sleepers, between buckets that are
//! not the ones the search visits, is made. A search that went round for the epoch would never end; each test stops it at a cap of lock takes.
use kcore::futex::{Buckets, FutexTable, Futexes, Key, Left, LocalBuckets, ProcIndex, ALL_BITS};
use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::{Cell, RefCell};
use std::rc::Rc;

thread_local! {
    static COUNTING: Cell<bool> = const { Cell::new(false) };
    static ALLOCS: Cell<usize> = const { Cell::new(0) };
}

struct Counting;

// SAFETY: forwards every call to the system allocator unchanged; the thread-local only counts.
unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, l: Layout) -> *mut u8 {
        let _ = COUNTING.try_with(|c| {
            if c.get() {
                let _ = ALLOCS.try_with(|a| a.set(a.get() + 1));
            }
        });
        System.alloc(l)
    }
    unsafe fn dealloc(&self, p: *mut u8, l: Layout) {
        System.dealloc(p, l)
    }
}

#[global_allocator]
static A: Counting = Counting;

/// What runs before each take of a lock: the traffic.
type Hook = Box<dyn Fn(usize)>;

/// The table's locks, with a hook that runs before each take and a cap on the takes.
struct Busy {
    inner: LocalBuckets,
    takes: Cell<usize>,
    cap: usize,
    in_hook: Cell<bool>,
    hook: RefCell<Option<Hook>>,
}

struct Handle(Rc<Busy>);

impl Handle {
    /// A step of the call under test: counted against the cap, and followed by the traffic.
    fn step(&self) {
        let busy = &self.0;
        if busy.in_hook.get() {
            return;
        }
        busy.takes.set(busy.takes.get() + 1);
        assert!(
            busy.takes.get() <= busy.cap,
            "the call took {} locks or epochs: it goes round again for requeues that are not its own",
            busy.takes.get()
        );
        if let Some(h) = &*busy.hook.borrow() {
            busy.in_hook.set(true);
            let was = COUNTING.with(|c| c.replace(false)); // (the traffic's own allocations are not the search's)
            h(busy.takes.get());
            COUNTING.with(|c| c.set(was));
            busy.in_hook.set(false);
        }
    }
}

impl Buckets for Handle {
    fn count(&self) -> usize {
        self.0.inner.count()
    }
    fn with<R>(&self, b: usize, f: impl FnOnce(&mut Futexes) -> R) -> R {
        self.step();
        self.0.inner.with(b, f)
    }
    // (a read of the table's epoch is a step too: a pass that reads it, as the old ones did, meets the traffic there as well)
    fn requeue_epoch(&self) -> &std::sync::atomic::AtomicU64 {
        self.step();
        self.0.inner.requeue_epoch()
    }
}

fn machine(buckets: usize, cap: usize) -> (Rc<Busy>, FutexTable<Handle>, Rc<FutexTable<Handle>>) {
    let busy = Rc::new(Busy {
        inner: LocalBuckets::with_buckets(buckets),
        takes: Cell::new(0),
        cap,
        in_hook: Cell::new(false),
        hook: RefCell::new(None),
    });
    (
        busy.clone(),
        FutexTable::new(Handle(busy.clone())),
        Rc::new(FutexTable::new(Handle(busy))),
    )
}

/// `n` distinct keys whose buckets are all different from each other and from `avoid`.
fn keys_in_other_buckets(t: &FutexTable<Handle>, n: usize, avoid: &[usize]) -> Vec<Key> {
    let mut out: Vec<Key> = Vec::new();
    let mut used: Vec<usize> = avoid.to_vec();
    let mut off = 0x10_000u64;
    while out.len() < n {
        let k = Key::shared(kcore::aspace::VmoRef { id: 99, uid: 99 }, off);
        off += 4;
        let b = t.bucket_of(k);
        if !used.contains(&b) {
            used.push(b);
            out.push(k);
        }
    }
    out
}

/// A sleeper requeued and then woken leaves nothing to find; its give-up looks through the chain and answers `Gone`, in as many lock takes as the chain and its
/// check need, while other sleepers are requeued between two unrelated buckets before every one of them.
#[test]
fn requeues_of_other_sleepers_do_not_lengthen_a_search() {
    let (_busy, t, other) = machine(1024, 40);
    let (k1, k2) = (
        Key::shared(kcore::aspace::VmoRef { id: 7, uid: 7 }, 0x40),
        Key::shared(kcore::aspace::VmoRef { id: 7, uid: 7 }, 0x80),
    );
    let mark = t
        .enqueue_if(k1, (1, ALL_BITS), 1, || true)
        .unwrap()
        .unwrap();
    assert_eq!(
        t.requeue((k1, k2), (0, 1), || true, |_| {}).unwrap(),
        Some((0, 1))
    );
    assert_eq!(t.wake(k2, 1).unwrap().to_vec(), [1]);
    let ks = keys_in_other_buckets(&t, 2, &[t.bucket_of(k1), t.bucket_of(k2)]);
    // two sleepers of other processes, on a shared futex, bounced between two other buckets
    for w in [50u64, 51] {
        other
            .enqueue_if(ks[0], (3, ALL_BITS), w, || true)
            .unwrap()
            .unwrap();
    }
    let (o, a, b) = (other.clone(), ks[0], ks[1]);
    *_busy.hook.borrow_mut() = Some(Box::new(move |_| {
        let _ = o.requeue((a, b), (0, 1), || true, |_| {});
        let _ = o.requeue((b, a), (0, 1), || true, |_| {});
    }));
    _busy.takes.set(0);
    assert_eq!(t.leave_at(k1, mark, 1), Left::Gone);
    // (the chain is two buckets and its check two more: a few takes, whatever the traffic)
    assert!(_busy.takes.get() <= 8, "{} takes", _busy.takes.get());
}

/// The end of a process visits the buckets it has sleepers in, once each, while other processes' sleepers are requeued all the time.
#[test]
fn requeues_of_other_processes_do_not_lengthen_the_end_of_a_process() {
    let (busy, t, other) = machine(1024, 200);
    let mine = ProcIndex::new(1024).unwrap();
    let keys = [
        Key::private(1, 0x1000),
        Key::private(1, 0x2000),
        Key::shared(kcore::aspace::VmoRef { id: 7, uid: 7 }, 0x80),
    ];
    for (w, k) in keys.iter().enumerate() {
        t.enqueue_indexed(*k, (1, ALL_BITS), w as u64 + 1, Some(&mine), || true)
            .unwrap()
            .unwrap();
    }
    let avoid: Vec<usize> = keys.iter().map(|k| t.bucket_of(*k)).collect();
    let ks = keys_in_other_buckets(&t, 2, &avoid);
    let theirs = ProcIndex::new(1024).unwrap();
    for w in [50u64, 51] {
        other
            .enqueue_indexed(ks[0], (3, ALL_BITS), w, Some(&theirs), || true)
            .unwrap()
            .unwrap();
    }
    let (o, a, b) = (other.clone(), ks[0], ks[1]);
    *busy.hook.borrow_mut() = Some(Box::new(move |_| {
        let _ = o.requeue((a, b), (0, 1), || true, |_| {});
        let _ = o.requeue((b, a), (0, 1), || true, |_| {});
    }));
    let buckets = mine.count();
    busy.takes.set(0);
    t.forget_process_quiet(1, &mine);
    assert_eq!(busy.takes.get(), buckets, "one visit to each bucket, once");
    assert!(mine.is_empty());
}

/// The sets of a search are made once for all its rounds: with the table at 1024 buckets (16 words each, beyond the inline four) a search that goes round
/// several times, because sleepers keep arriving in the buckets it looked at, allocates its two sets once.
#[test]
fn a_search_makes_its_sets_once() {
    let (busy, t, other) = machine(1024, 60);
    let (k1, k2) = (
        Key::shared(kcore::aspace::VmoRef { id: 7, uid: 7 }, 0x40),
        Key::shared(kcore::aspace::VmoRef { id: 7, uid: 7 }, 0x80),
    );
    let mark = t
        .enqueue_if(k1, (1, ALL_BITS), 1, || true)
        .unwrap()
        .unwrap();
    assert_eq!(
        t.requeue((k1, k2), (0, 1), || true, |_| {}).unwrap(),
        Some((0, 1))
    );
    assert_eq!(t.wake(k2, 1).unwrap().to_vec(), [1]);
    // another process's sleepers are requeued **into** the second bucket, the first ten times a lock is taken: the look must go round
    let ks = keys_in_other_buckets(&t, 1, &[t.bucket_of(k1), t.bucket_of(k2)]);
    for w in 50..60u64 {
        other
            .enqueue_if(ks[0], (3, ALL_BITS), w, || true)
            .unwrap()
            .unwrap();
    }
    let (o, a, b) = (other.clone(), ks[0], k2);
    *busy.hook.borrow_mut() = Some(Box::new(move |take| {
        if take <= 10 {
            let _ = o.requeue((a, b), (0, 1), || true, |_| {});
        }
    }));
    busy.takes.set(0);
    ALLOCS.with(|a| a.set(0));
    COUNTING.with(|c| c.set(true));
    let r = t.leave_at(k1, mark, 1);
    COUNTING.with(|c| c.set(false));
    assert_eq!(r, Left::Gone);
    assert!(
        busy.takes.get() > 8,
        "the search went round more than once ({} takes)",
        busy.takes.get()
    );
    assert_eq!(
        ALLOCS.with(|a| a.get()),
        2,
        "two sets, made once, for {} takes",
        busy.takes.get()
    );
}
