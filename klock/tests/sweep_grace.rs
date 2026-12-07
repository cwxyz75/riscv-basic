//! SW1 with no `OBJ0` (OSP4 part 3): a handle in flight from a message to a reader's table is moved inside one epoch read section, and a sweep's
//! start waits the sections out (`Domain::grace_begin`, `Domain::grace_over`) before it reads the roots. The model: one object `X`, in a queued
//! message at first; a mover (a hot `channel_read`) that, in one pin, takes `X` out of the message under the channel's lock (shading it if a pass is
//! marking) and inserts it into its table under the table's lock (shading it again if a pass is marking); and a sweeper that starts a pass (the
//! phase to marking), waits the grace period, reads the roots (the table, under its lock), marks through the channel (the message, and the grey
//! mark, under the channel's lock), moves to sweeping and frees `X` if nothing marked it. `X` must never be freed while it is in the table. Run with
//!   RUSTFLAGS="--cfg loom"    cargo test -p klock --release --test sweep_grace
//!   RUSTFLAGS="--cfg shuttle" cargo test -p klock --release --test sweep_grace
//! and the negative control (it must FAIL; `make os-models-loom`, `make os-models-shuttle`):
//!   --features fault-epoch-grace-early   `grace_over` says the period ended at once (the sweep reads the roots with a take-out still in flight)
#![cfg(any(loom, shuttle))]
use kcore::sync::{AtomicU8, Ordering};
use klock::epoch::{Config, Domain};
use klock::{Class, Machine};

#[cfg(loom)]
use loom::{
    sync::{Arc, Mutex},
    thread,
};
#[cfg(shuttle)]
use shuttle::{
    sync::{Arc, Mutex},
    thread,
};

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
    trigger: 4,
};
const SWEEPER: usize = 0;
const MOVER: usize = 1;

const IDLE: u8 = 0;
const MARKING: u8 = 1;
const SWEEPING: u8 = 2;

/// What the channel's lock covers: is `X` still in the message, and is it grey.
struct Chan {
    in_msg: bool,
    grey: bool,
}

struct World {
    domain: Domain<M, u32>,
    /// The pass's phase (`Shared::phase`): written by the sweeper, read with no lock by a shade.
    phase: AtomicU8,
    chan: Mutex<Chan>,
    /// The reader's table (`HT`): does it hold `X`.
    table: Mutex<bool>,
    /// The sweeper freed `X`.
    freed: Mutex<bool>,
}

impl World {
    fn marking(&self) -> bool {
        self.phase.load(Ordering::Acquire) == MARKING
    }
}

fn model() {
    ME.with(|m| m.set(2)); // (the model's main thread owns no record)
    let w = Arc::new(World {
        domain: Domain::new(2, CFG),
        phase: AtomicU8::new(IDLE),
        chan: Mutex::new(Chan {
            in_msg: true,
            grey: false,
        }),
        table: Mutex::new(false),
        freed: Mutex::new(false),
    });
    let mover = {
        let w = w.clone();
        thread::spawn(move || {
            ME.with(|m| m.set(MOVER));
            let pin = w.domain.pin();
            {
                // the take-out, under the channel's lock (`read_out`: shaded if a pass is marking)
                let mut c = w.chan.lock().unwrap();
                c.in_msg = false;
                if w.marking() {
                    c.grey = true;
                }
            }
            thread::yield_now(); // (in neither place: the window SW1 is about)
            {
                // the insert, under the table's lock (`HandleTable::insert` shades while marking)
                let mut t = w.table.lock().unwrap();
                *t = true;
                if w.marking() {
                    w.chan.lock().unwrap().grey = true;
                }
            }
            drop(pin);
        })
    };
    let sweeper = {
        let w = w.clone();
        thread::spawn(move || {
            ME.with(|m| m.set(SWEEPER));
            // the pass's start (`sweep_begin_pending`: the phase, SeqCst), then the grace period it waits out before the roots
            w.phase.store(MARKING, Ordering::SeqCst);
            let tag = w.domain.grace_begin();
            while !w.domain.grace_over(tag) {
                thread::yield_now();
            }
            let root = *w.table.lock().unwrap();
            let marked = {
                let c = w.chan.lock().unwrap();
                root || c.in_msg || c.grey
            };
            w.phase.store(SWEEPING, Ordering::SeqCst);
            if !marked {
                *w.freed.lock().unwrap() = true;
            }
        })
    };
    mover.join().unwrap();
    sweeper.join().unwrap();
    assert!(
        !(*w.table.lock().unwrap() && *w.freed.lock().unwrap()),
        "a handle in flight during a sweep's start was freed while in the reader's table"
    );
}

/// T346 (OD160): schedules known to show a planted fault, run before the random search so that the fault's negative control is caught on every run,
/// not on most (a random search alone missed `fault-cpu-alarm-no-retry` and `fault-takeout-no-shade` about one run in thirty). Each seed is one
/// schedule of shuttle's random scheduler: the one it prints as "failing seed" when a run catches the fault, replayed with
/// `check_random_with_seed(.., seed, 1)`. Without the fault they are a few more schedules of the search. A seed names a schedule of this model over
/// this code: when a change moves the schedules and a control is no longer caught (`scripts/neg_control.sh` says so), run the control's command
/// with the fault, take the new "failing seed" lines from its output and put them here.
#[cfg(shuttle)]
fn known_schedules(f: impl Fn() + Send + Sync + 'static, seeds: &[u64]) {
    let f = std::sync::Arc::new(f);
    for &seed in seeds {
        let f = f.clone();
        shuttle::check_random_with_seed(move || f(), seed, 1);
    }
}

#[test]
fn a_handle_in_flight_is_never_freed_under_its_new_table() {
    #[cfg(loom)]
    {
        let mut b = loom::model::Builder::new();
        b.preemption_bound = Some(3);
        b.check(model);
    }
    #[cfg(shuttle)]
    {
        // (`fault-epoch-grace-early`)
        known_schedules(model, &[15865673833177748852, 17795014063686321734]);
        shuttle::check_pct(model, 5000, 3);
        shuttle::check_random(model, 20_000);
    }
}
