//! IPF3: a shared futex's key and word are resolved with no global lock, under the caller's `AS` lock and the family's `VMO` lock, and the `AS` lock is
//! held to the enqueue. What races it here: another process makes a child of the VMO (a snapshot, which needs no `AS`) and then writes the word through a
//! frame the copy-on-write gives it. The snapshot fences the source's writes to the pages it took until its walk has write-protected every mapping, each
//! under its space's `AS`: the store comes after the walk has had the waiter's `AS`, though maybe before the fault's sync has moved the waiter's
//! translation (a sibling thread of the writer stores as soon as the new frame is mapped). The wake names the futex by (VMO, offset), not by a frame. So a
//! sleeper either compared before the walk, and is queued when the wake comes, or finds the VMO has a child and is refused. The negative control releases
//! `AS` between the resolution and the enqueue: the walk and the store pass in between, the sleeper compares a frame nobody writes any more, and sleeps for
//! ever. A model of the protocol over the real bucket (the lock scope it checks is in the kernel crate). Run with
//!   RUSTFLAGS="--cfg loom" cargo test -p kcore --release --test futex_shared_concurrency
//! (`make os-models-loom-waits` does). Without the cfg this file is empty.
#![cfg(loom)]

use kcore::aspace::VmoRef;
use kcore::futex::{Arena, Futexes, Key, ALL_BITS};
use kcore::sync::{AtomicU32, Ordering};
use loom::sync::{Arc, Mutex};
use loom::thread;

const VMO: VmoRef = VmoRef { id: 7, uid: 7 };
const WAITER: u64 = 1;

/// What the model keeps: the waiter's translation of the word's page (its `AS` lock), the VMO's family (does it have a child: `futex_stable`), the two
/// frames the word can be in, and the futex's bucket.
struct World {
    space: Mutex<usize>,
    has_child: Mutex<bool>,
    frames: [AtomicU32; 2],
    bucket: Mutex<Futexes>,
    /// The waiter's node (NR10: a sleeper is its thread's own node, made before the model's threads run).
    nodes: Arena,
}

/// `futex_wait(word, 0, SHARED)`: true if the thread went to sleep. `as_held`: the `AS` lock is kept from the resolution to the enqueue (the kernel).
fn wait(w: &World, key: Key, as_held: bool) -> bool {
    let space = w.space.lock().unwrap();
    if *w.has_child.lock().unwrap() {
        return false; // BAD_STATE
    }
    let frame = *space;
    let held = as_held.then_some(space);
    let mut bucket = w.bucket.lock().unwrap();
    let sleeps = w.frames[frame].load(Ordering::SeqCst) == 0;
    if sleeps {
        let node = w.nodes.get(WAITER).unwrap();
        bucket.enqueue(&w.nodes, key, ALL_BITS, node);
    }
    drop(bucket);
    drop(held);
    sleeps
}

/// Another process: a child of the VMO is made (the fence is up), the walk takes the waiter's `AS` (the fence comes down), a write faults and the word goes
/// to a new frame, the user stores 1 through it and wakes; the fault's sync moves the waiter's translation last (the worst case). How many it woke.
fn write_and_wake(w: &World, key: Key) -> usize {
    *w.has_child.lock().unwrap() = true;
    drop(w.space.lock().unwrap()); // the walk's write protect: no store can pass the fence before it
    w.frames[1].store(1, Ordering::SeqCst); // the new frame: a copy of the old one, then the user's store
    let woken = w.bucket.lock().unwrap().wake(&w.nodes, key, 1);
    *w.space.lock().unwrap() = 1;
    woken.len()
}

fn run(as_held: bool) {
    loom::model(move || {
        let w = Arc::new(World {
            space: Mutex::new(0),
            has_child: Mutex::new(false),
            frames: [AtomicU32::new(0), AtomicU32::new(0)],
            bucket: Mutex::new(Futexes::new()),
            nodes: Arena::of([WAITER]),
        });
        let key = Key::shared(VMO, 0x40);
        let other = w.clone();
        let writer = thread::spawn(move || write_and_wake(&other, key));
        let slept = wait(&w, key, as_held);
        let woken = writer.join().unwrap();
        assert_eq!(
            woken,
            usize::from(slept),
            "a shared sleeper was left on a word that was written and woken"
        );
    });
}

#[test]
fn a_shared_wait_holding_as_to_its_enqueue_loses_no_wake() {
    run(true);
}

#[test]
#[should_panic(expected = "a shared sleeper was left")]
fn negative_control_releasing_as_before_the_enqueue_loses_the_wake() {
    run(false);
}
