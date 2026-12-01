//! The `ran_on` mask race (OD158 (1), TLB2, SCHED-SMP-SPEC 3.10) under the concurrency checkers. Run with
//!   RUSTFLAGS="--cfg loom"    cargo test -p kcore --release --test ran_on_concurrency
//!   RUSTFLAGS="--cfg shuttle" cargo test -p kcore --release --test ran_on_concurrency
//! (`make os-test` does both). Without either cfg this file is empty.
//!
//! The race is a store-buffering shape. A hart installing the address space **notes** itself in `ran_on` and then walks the table (its translations are
//! cached from that point); the unmapper **clears the entry** and then reads `ran_on` to see whom to flush. Either the unmapper sees the hart's bit
//! (and flushes it, whatever it cached), or the hart's walk happens after the clear and caches nothing stale. The forbidden outcome is both at once:
//! the hart cached the old entry **and** the unmapper did not see its bit. The two program orders are what keep it out, so each has a mutation that must
//! be caught: the hart walking before it notes itself, and the unmapper reading the set before it clears the entry.
#![cfg(any(loom, shuttle))]

use kcore::ranon::{targets, RanOn};
use kcore::sync::{AtomicU64, Ordering};

#[cfg(loom)]
use loom::{sync::Arc, thread};
#[cfg(shuttle)]
use shuttle::{sync::Arc, thread};

/// The hart that installs (index 1) and the one that unmaps (index 0).
const INSTALLER: usize = 1;
const UNMAPPER: usize = 0;

#[derive(Clone, Copy, PartialEq)]
enum Order {
    /// What the kernel does: note, then walk; clear, then read the set.
    Right,
    /// Mutation: the hart's walk comes before it notes itself (the bit set after `satp` was loaded).
    WalkThenNote,
    /// Mutation: the unmapper reads the set before it clears the entry.
    ReadThenClear,
}

/// One round of the race. The entry is 1 (mapped) until the unmapper clears it; what the hart's walk reads is what its TLB holds.
fn race(order: Order) {
    let ran = Arc::new(RanOn::new());
    let entry = Arc::new(AtomicU64::new(1));
    let cached = Arc::new(AtomicU64::new(0));
    let hart = {
        let (ran, entry, cached) = (ran.clone(), entry.clone(), cached.clone());
        thread::spawn(move || {
            if order == Order::WalkThenNote {
                cached.store(entry.load(Ordering::Relaxed), Ordering::Relaxed);
                ran.note(INSTALLER);
            } else {
                ran.note(INSTALLER);
                cached.store(entry.load(Ordering::Relaxed), Ordering::Relaxed);
            }
        })
    };
    let set = if order == Order::ReadThenClear {
        let set = ran.peek();
        entry.store(0, Ordering::Relaxed);
        set
    } else {
        entry.store(0, Ordering::Relaxed);
        ran.targets_after_change()
    };
    hart.join().unwrap();
    let reached = targets(set, u64::MAX, UNMAPPER);
    let stale = cached.load(Ordering::Relaxed) == 1;
    assert!(
        !stale || reached & (1 << INSTALLER) != 0,
        "a hart cached the entry the unmapper cleared, and was not in the set it read: a stale translation"
    );
}

fn explore(order: Order) {
    #[cfg(loom)]
    loom::model(move || race(order));
    #[cfg(shuttle)]
    shuttle::check_random(move || race(order), 5000);
}

fn caught(order: Order) -> String {
    let payload = std::panic::catch_unwind(|| explore(order))
        .expect_err("the broken order was not caught by the model");
    payload
        .downcast_ref::<String>()
        .cloned()
        .or_else(|| payload.downcast_ref::<&str>().map(|s| s.to_string()))
        .unwrap_or_default()
}

#[test]
fn a_hart_that_notes_before_it_walks_is_flushed_when_it_cached_the_entry() {
    explore(Order::Right);
}

#[test]
fn a_hart_that_walks_before_it_notes_itself_is_caught() {
    let msg = caught(Order::WalkThenNote);
    assert!(
        msg.contains("stale translation"),
        "caught by another panic: {msg}"
    );
}

#[test]
fn an_unmapper_that_reads_the_set_before_it_clears_the_entry_is_caught() {
    let msg = caught(Order::ReadThenClear);
    assert!(
        msg.contains("stale translation"),
        "caught by another panic: {msg}"
    );
}
