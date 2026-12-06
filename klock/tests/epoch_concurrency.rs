//! The epoch scheme under loom and shuttle (OSP2): a reader that is inside a section never has the item it found given back under it, whatever the
//! interleaving and whatever the memory model lets the loads see. Run with
//!   RUSTFLAGS="--cfg loom"    cargo test -p klock --release --test epoch_concurrency
//!   RUSTFLAGS="--cfg shuttle" cargo test -p klock --release --test epoch_concurrency
//! and, for each negative control (each must FAIL; `make os-models-loom`, `make os-models-shuttle`):
//!   --features fault-epoch-reclaim-early        an item is given back one epoch after its retire, not two
//!   --features fault-epoch-no-fence             a pin without the fence after its store of the epoch (loom only: shuttle's memory is sequentially consistent)
//!   --features fault-epoch-ignore-participant   `advance` never looks at the last hart
//!
//! The model: a one-cell "table" holding an item, a flag set when the item's memory is given back, three participants (the writer, a hart that
//! never pins, and the reader, which is the last one so that the third control has something to ignore). The table's loads and stores are
//! `Relaxed`, so the order comes from the scheme's own fences, not from the model's accesses.
#![cfg(any(loom, shuttle))]
use kcore::sync::{AtomicBool, AtomicU64, Ordering};
use klock::epoch::{Config, Domain};
use klock::{Class, Machine};

#[cfg(loom)]
use loom::{sync::Arc, thread};
#[cfg(shuttle)]
use shuttle::{sync::Arc, thread};

struct M;
#[cfg(loom)]
loom::thread_local!(static ME: std::cell::Cell<usize> = std::cell::Cell::new(usize::MAX));
#[cfg(shuttle)]
shuttle::thread_local!(static ME: std::cell::Cell<usize> = std::cell::Cell::new(usize::MAX));
impl Machine for M {
    fn irq_save() -> bool {
        true
    }
    fn irq_restore(_: bool) {}
    fn hart() -> usize {
        ME.with(|m| m.get())
    }
    fn relax() {
        thread::yield_now();
    }
    fn acquired(_: Class, _: u32) {}
    fn released(_: Class, _: u32) {}
}

const CFG: Config = Config {
    bag_cap: 4,
    trigger: 4, // (no advance inside a retire: the writer's advances are the model's own steps)
};
const WRITER: usize = 0;
const READER: usize = 2;

struct World {
    domain: Domain<M, u32>,
    /// The table's one cell: 1 while the item is reachable, 0 once the writer removed it.
    table: AtomicU64,
    /// Set by the reclaim callback: the item's memory was given back.
    freed: AtomicBool,
}

/// The writer removes the item, retires it and does what a hart does at its safe points: advance twice and reclaim. The reader pins, looks the item up
/// and, if it found it, looks again at its memory (after a yield, so the writer can run) before it unpins.
fn model(readers: &'static [usize]) {
    ME.with(|m| m.set(3)); // (the model's main thread owns no record)
    let w = Arc::new(World {
        domain: Domain::new(3, CFG),
        table: AtomicU64::new(1),
        freed: AtomicBool::new(false),
    });
    let writer = {
        let w = w.clone();
        thread::spawn(move || {
            ME.with(|m| m.set(WRITER));
            w.table.store(0, Ordering::Relaxed); // removed from the table first
            w.domain.retire(1).expect("the bag has room");
            for _ in 0..2 {
                w.domain.advance();
            }
            w.domain.reclaim(|_| w.freed.store(true, Ordering::Relaxed));
        })
    };
    let hs: Vec<_> = readers
        .iter()
        .map(|&hart| {
            let w = w.clone();
            thread::spawn(move || {
                ME.with(|m| m.set(hart));
                let pin = w.domain.pin();
                if w.table.load(Ordering::Relaxed) != 0 {
                    // found: the item must stay until the section ends
                    assert!(
                        !w.freed.load(Ordering::Relaxed),
                        "the item was given back before the section that found it ended"
                    );
                    thread::yield_now();
                    assert!(
                        !w.freed.load(Ordering::Relaxed),
                        "the item was given back before the section that found it ended"
                    );
                }
                drop(pin);
            })
        })
        .collect();
    writer.join().unwrap();
    for h in hs {
        h.join().unwrap();
    }
    // and, with the reader gone, the item does come back
    ME.with(|m| m.set(WRITER));
    w.domain.advance();
    w.domain.advance();
    w.domain.reclaim(|_| w.freed.store(true, Ordering::Relaxed));
    assert!(w.freed.load(Ordering::Relaxed), "the item never came back");
}

fn explore(readers: &'static [usize]) {
    #[cfg(loom)]
    {
        let mut b = loom::model::Builder::new();
        b.preemption_bound = Some(3);
        b.check(move || model(readers));
    }
    #[cfg(shuttle)]
    {
        // (the writer must run its dozen steps between two of the reader's: a random walk finds that rarely, the PCT scheduler's few forced
        // preemption points find it at once)
        shuttle::check_pct(move || model(readers), 5000, 3);
        shuttle::check_random(move || model(readers), 20_000);
    }
}

#[test]
fn a_reader_in_a_section_never_sees_the_item_given_back() {
    explore(&[READER]);
}

#[cfg(shuttle)]
#[test]
fn two_readers_on_two_harts_are_both_held_for() {
    // (shuttle only: loom's state space for a second reader is large)
    explore(&[1, READER]);
}
