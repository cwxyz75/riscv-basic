//! IPF3: a shared futex's key and word are resolved with no global lock, under the caller's `AS` lock and the family's `VMO` lock, and the `AS` lock is
//! held to the enqueue. What races it here: another process makes a child of the VMO (a snapshot, which needs no `AS`), then writes the word through a
//! frame the copy-on-write gave it. The writer's store comes after its fault's sync has moved every mapping's translation under that space's `AS` lock,
//! and its wake names the futex by (VMO, offset), not by a frame. So a sleeper compared the word the writer stored to, or is on its queue when the wake
//! comes. The negative control releases `AS` between the resolution and the enqueue: the sleeper compares a frame nobody writes any more, and sleeps for
//! ever. Run with
//!   RUSTFLAGS="--cfg loom" cargo test -p kcore --release --test futex_shared_concurrency
//! (`make os-models-loom-waits` does). Without the cfg this file is empty.
#![cfg(loom)]

use kcore::futex::{Futexes, Key};
use kcore::sync::{AtomicU32, Ordering};
use loom::sync::{Arc, Mutex};
use loom::thread;

const VMO: u64 = 7;
const WAITER: u64 = 1;

/// What the model keeps: the waiter's translation of the word's page (its `AS` lock), the VMO's family (does it have a child: `futex_stable`), the two
/// frames the word can be in, and the futex's bucket.
struct World {
    space: Mutex<usize>,
    has_child: Mutex<bool>,
    frames: [AtomicU32; 2],
    bucket: Mutex<Futexes>,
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
        bucket.wait(key, WAITER).unwrap();
    }
    drop(bucket);
    drop(held);
    sleeps
}

/// Another process: a child of the VMO is made, a write faults and the word goes to a new frame, the fault's sync moves the waiter's translation, the
/// user stores 1 and wakes. How many it woke.
fn write_and_wake(w: &World, key: Key) -> usize {
    *w.has_child.lock().unwrap() = true;
    // (the copy: the new frame holds what the old one held, 0)
    *w.space.lock().unwrap() = 1;
    w.frames[1].store(1, Ordering::SeqCst);
    let woken = w.bucket.lock().unwrap().wake(key, 1).unwrap();
    woken.len()
}

fn run(as_held: bool) {
    loom::model(move || {
        let w = Arc::new(World {
            space: Mutex::new(0),
            has_child: Mutex::new(false),
            frames: [AtomicU32::new(0), AtomicU32::new(0)],
            bucket: Mutex::new(Futexes::new()),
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
