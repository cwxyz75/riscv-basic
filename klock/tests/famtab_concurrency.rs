//! The VMO store's table of families under loom and shuttle (MLK3, OD315 (4), OD347): `klock::famtab::Famtab` itself, with the kernel's code and small sizes
//! (chunks of two slots, a cache of two), over a model cell whose every touch checks that it was not freed.
//!
//! Checked:
//! * **A lookup racing the family's death and the last unpin never yields a freed cell.** One hart looks a tag up (a read section, then a pin), another
//!   removes the family and gives its pins back, each hart's retired cells are reclaimed at the end, and the cell is freed exactly once, only after every
//!   reader that could hold it has left its section (`Cell::hdr` panics on a freed cell). A tag the family's slot was given to a later family is never
//!   found by the old tag.
//! * **A tag that came round** (VID2: the generation wraps, so a later family of the slot can have an earlier one's tag): a lookup of it racing the
//!   removal and the later family's publish finds nothing, the old family (pinned before it died) or the later one, never a freed cell.
//! * **A family pushed on a queue from two harts is on it once and served**: two harts push the same family (one push says so, the other finds the flag);
//!   a consumer that serves it clears the flag, so a push after it is a new entry, and pushes and pops balance (each queue pin is given back).
//! * **A family that dies while it is queued is freed only after the consumer that pops it has given the queue's pin back.**
//!
//! Run with
//!   RUSTFLAGS="--cfg loom"    cargo test -p klock --release --test famtab_concurrency --target-dir target/loom
//!   RUSTFLAGS="--cfg shuttle" cargo test -p klock --release --test famtab_concurrency --target-dir target/shuttle
//! and, for each negative control (each must FAIL; `make os-models-loom`, `make os-models-shuttle`):
//!   --features fault-famtab-free-early      the last unpin of a dead family's cell frees it at once, not through the epoch
//!   --features fault-famtab-queue-no-flag   a family's flag is looked at and set in two steps, so two pushes of it put it on twice
//!   --features fault-famtab-hint-order      a consumer that found its queue empty looks and reads the dead count before it lowers the hint
#![cfg(any(loom, shuttle))]
use kcore::sync::{AtomicBool, AtomicUsize, Ordering};
use klock::epoch::{Config, Domain};
use klock::famtab::{idle_look, note_dead, Epoch, Fam, Famtab, Hdr, Private, Queue};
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

fn be(hart: usize) {
    ME.with(|m| m.set(hart));
}

const HARTS: usize = 3;

/// A model family's cell: the header the table keeps, and a flag the epoch's free sets. Touching the header of a freed cell panics.
struct Cell {
    hdr: Hdr,
    freed: AtomicBool,
}

impl Fam for Cell {
    fn hdr(&self) -> &Hdr {
        assert!(
            !self.freed.load(Ordering::SeqCst),
            "a freed cell was reached"
        );
        &self.hdr
    }
}

struct World {
    tab: Famtab<M>,
    domain: Domain<M, usize>,
    /// Cells freed (by the epoch's reclaim, or at once by the negative control).
    frees: AtomicUsize,
}

impl World {
    fn mark_freed(&self, a: usize) {
        // SAFETY: a cell made by `make` and not dropped until the model's end (`finish`).
        let c = unsafe { &*(a as *const Cell) };
        assert!(
            !c.freed.swap(true, Ordering::SeqCst),
            "a cell was freed twice"
        );
        self.frees.fetch_add(1, Ordering::SeqCst);
    }
}

impl Epoch for World {
    fn read<R>(&self, f: impl FnOnce() -> R) -> R {
        let _pin = self.domain.pin();
        f()
    }
    fn retire(&self, addr: usize) {
        if self.domain.retire(addr).is_err() {
            panic!("the model's bag is full");
        }
    }
    fn free_now(&self, addr: usize) {
        self.mark_freed(addr);
    }
}

fn world() -> Arc<World> {
    Arc::new(World {
        tab: Famtab::new(HARTS, 2, 4, 8, kcore::vmofam::MIN_INDEX_BITS),
        domain: Domain::new(
            HARTS,
            Config {
                bag_cap: 4,
                trigger: 4,
            },
        ),
        frees: AtomicUsize::new(0),
    })
}

/// A family with one pin, the creator's: a slot, a cell, published.
fn make(w: &World) -> (u32, usize) {
    let (i, tag) = w.tab.reserve().expect("the model's table has room");
    let c = Box::new(Cell {
        hdr: Hdr::new(tag, 1),
        freed: AtomicBool::new(false),
    });
    let a = Box::into_raw(c) as usize;
    w.tab.publish(i, a);
    (tag, a)
}

fn cell(a: usize) -> &'static Cell {
    // SAFETY: a cell made by `make`, dropped only at the model's end, after every thread is gone.
    unsafe { &*(a as *const Cell) }
}

/// A safe point: what the epoch says is due is freed.
fn reclaim(w: &World) {
    w.domain.reclaim(|a| w.mark_freed(a));
}

/// The end: every hart's bag reclaimed (no one is pinned now) and the cells dropped.
fn finish(w: Arc<World>, cells: &[usize]) {
    for h in 0..HARTS {
        be(h);
        w.domain.advance();
        w.domain.advance();
        reclaim(&w);
    }
    be(usize::MAX);
    for &a in cells {
        // SAFETY: made by `make` as a leaked box, dropped once, with no thread left to reach it.
        drop(unsafe { Box::from_raw(a as *mut Cell) });
    }
}

/// A lookup against the death of the family and the last unpin: hart 1 looks the tag up and reads the cell it found; hart 0 removes the family and gives
/// both its pins back (the creator's and the removal's), then settles and makes the next family, which takes the old slot with a new generation. The
/// reader finds the old family or nothing, never the new one by the old tag, and never a freed cell; the one cell is freed once, at the end or once the
/// reader has let go.
fn lookup_model() {
    let w = world();
    be(0);
    let (tag, a) = make(&w);
    let reader = {
        let w = w.clone();
        thread::spawn(move || {
            be(1);
            if let Some(got) = w.tab.lookup::<Cell, _>(&*w, tag) {
                let c = cell(got);
                assert_eq!(c.hdr().tag(), tag, "a lookup found another family's cell");
                assert!(!c.hdr().is_dead() || c.hdr().pins() >= 1);
                thread::yield_now();
                // (held: the pin keeps it, whatever the other hart does)
                assert_eq!(c.hdr().tag(), tag);
                w.tab.release::<Cell, _>(&*w, got);
            }
            w.domain.advance();
            reclaim(&w);
        })
    };
    w.tab.remove_family(cell(a));
    w.tab.release::<Cell, _>(&*w, a); // (the removal's pin)
    w.tab.release::<Cell, _>(&*w, a); // (the creator's)
    w.domain.advance();
    reclaim(&w);
    // (the next family takes the slot back, a generation on, while the reader may still hold the old tag)
    let (tag2, b) = make(&w);
    assert_ne!(tag2, tag, "a new family was given the old tag");
    reader.join().unwrap();
    assert!(
        w.tab.lookup::<Cell, _>(&*w, tag).is_none(),
        "the old tag finds a family after it went"
    );
    let got = w.tab.lookup::<Cell, _>(&*w, tag2).expect("the new family");
    assert_eq!(got, b);
    w.tab.release::<Cell, _>(&*w, got);
    be(0);
    w.tab.remove_family(cell(b));
    w.tab.release::<Cell, _>(&*w, b);
    w.tab.release::<Cell, _>(&*w, b);
    let frees_before = w.frees.load(Ordering::SeqCst);
    assert!(frees_before <= 2);
    finish(w.clone(), &[a, b]);
    assert_eq!(w.frees.load(Ordering::SeqCst), 2, "each cell is freed once");
}

/// VID2: **a tag that came round.** The slot's generation wraps, so the family made after A's removal can have A's tag (`force_generation` brings it round at
/// once). Hart 1 looks A's tag up while hart 0 removes A, gives its pins back and publishes B (the slot's next family, with the same tag). The outcomes are
/// exactly: nothing; A, pinned before it was dead (its cell is whole for as long as the pin is held, whatever hart 0 does); B (the caller's uid check, not the
/// table, tells it from A). Never a freed cell, never a cell of another tag. The cells are freed once each, through the epoch.
fn reused_tag_model() {
    let w = world();
    be(0);
    let (tag, a) = make(&w);
    let reader = {
        let w = w.clone();
        thread::spawn(move || {
            be(1);
            let found = w.tab.lookup::<Cell, _>(&*w, tag);
            if let Some(got) = found {
                let c = cell(got);
                assert_eq!(c.hdr().tag(), tag, "a lookup found a cell of another tag");
                assert!(c.hdr().pins() >= 1, "a pinned cell has a pin");
                thread::yield_now();
                // (held: the pin keeps the cell, A's or B's, whatever the other hart does)
                assert_eq!(c.hdr().tag(), tag);
                w.tab.release::<Cell, _>(&*w, got);
            }
            w.domain.advance();
            reclaim(&w);
            found
        })
    };
    w.tab.remove_family(cell(a));
    w.tab.release::<Cell, _>(&*w, a); // (the removal's pin)
    w.tab.release::<Cell, _>(&*w, a); // (the creator's)
    w.domain.advance();
    reclaim(&w);
    // (the slot is the one A had; its next generation is A's: the wrap, brought round)
    let i = w.tab.index_of(tag).expect("A's slot");
    w.tab.force_generation(i, tag >> w.tab.index_bits());
    let (tag_b, b) = make(&w);
    assert_eq!(tag_b, tag, "B has A's tag");
    assert_ne!(a, b);
    let found = reader.join().unwrap();
    assert!(
        matches!(found, None) || found == Some(a) || found == Some(b),
        "a lookup of the tag found a cell that is neither A nor B"
    );
    // (after the reader: the tag finds B, and only B)
    let got = w.tab.lookup::<Cell, _>(&*w, tag).expect("B");
    assert_eq!(got, b, "A is gone: the tag opens B");
    w.tab.release::<Cell, _>(&*w, got);
    be(0);
    w.tab.remove_family(cell(b));
    w.tab.release::<Cell, _>(&*w, b);
    w.tab.release::<Cell, _>(&*w, b);
    finish(w.clone(), &[a, b]);
    assert_eq!(w.frees.load(Ordering::SeqCst), 2, "each cell is freed once");
}

/// A family pushed from two harts is on the queue once: hart 0 and hart 1 push it (the creator's pin holds it); exactly one says it pushed. A consumer
/// takes it and serves it, which clears its flag; the queue's pin goes with it.
fn queue_once_model() {
    let w = world();
    let q = Arc::new(Queue::new());
    be(0);
    let (_tag, a) = make(&w);
    let pushers: Vec<_> = (0..2)
        .map(|h| {
            let q = q.clone();
            thread::spawn(move || {
                be(h);
                q.push(cell(a), 0)
            })
        })
        .collect();
    let pushed: usize = pushers
        .into_iter()
        .map(|t| usize::from(t.join().unwrap()))
        .sum();
    assert_eq!(pushed, 1, "a family pushed from two harts is queued once");
    let mut p = Private::new();
    // SAFETY: only this model's cells are pushed, all as queue 0 of a `Cell`.
    let got = unsafe { p.pop::<Cell>(&q, 0) };
    assert_eq!(got, Some(a), "the family is served");
    assert!(unsafe { p.pop::<Cell>(&q, 0) }.is_none(), "and only once");
    assert!(!cell(a).hdr().queued(0), "serving it clears its flag");
    assert_eq!(cell(a).hdr().pins(), 2, "the queue's pin is the consumer's");
    w.tab.release::<Cell, _>(&*w, a);
    assert_eq!(cell(a).hdr().pins(), 1);
    assert!(
        q.push(cell(a), 0),
        "a push after it was served is a new entry"
    );
    // SAFETY: as above.
    assert_eq!(unsafe { p.pop::<Cell>(&q, 0) }, Some(a));
    w.tab.release::<Cell, _>(&*w, a);
    w.tab.remove_family(cell(a));
    w.tab.release::<Cell, _>(&*w, a);
    w.tab.release::<Cell, _>(&*w, a);
    finish(w.clone(), &[a]);
    assert_eq!(w.frees.load(Ordering::SeqCst), 1);
}

/// Pushes racing a consumer: two harts push the family over and over (when they find it queued they do not), a third serves it; every push that said
/// it pushed is served exactly once and every queue pin comes back, whatever the interleaving.
fn queue_race_model() {
    let w = world();
    let q = Arc::new(Queue::new());
    let pushes = Arc::new(AtomicUsize::new(0));
    be(0);
    let (_tag, a) = make(&w);
    let pushers: Vec<_> = (0..2)
        .map(|h| {
            let (q, pushes) = (q.clone(), pushes.clone());
            thread::spawn(move || {
                be(h);
                for _ in 0..2 {
                    if q.push(cell(a), 0) {
                        pushes.fetch_add(1, Ordering::SeqCst);
                    }
                    thread::yield_now();
                }
            })
        })
        .collect();
    let served = Arc::new(AtomicUsize::new(0));
    let consumer = {
        let (w, q, served) = (w.clone(), q.clone(), served.clone());
        thread::spawn(move || {
            be(2);
            let mut p = Private::new();
            for _ in 0..3 {
                // SAFETY: only this model's cells are pushed, all as queue 0 of a `Cell`.
                while let Some(got) = unsafe { p.pop::<Cell>(&q, 0) } {
                    served.fetch_add(1, Ordering::SeqCst);
                    w.tab.release::<Cell, _>(&*w, got);
                }
                thread::yield_now();
            }
            p
        })
    };
    for t in pushers {
        t.join().unwrap();
    }
    let mut p = consumer.join().unwrap();
    // SAFETY: as above.
    while let Some(got) = unsafe { p.pop::<Cell>(&q, 0) } {
        served.fetch_add(1, Ordering::SeqCst);
        w.tab.release::<Cell, _>(&*w, got);
    }
    assert_eq!(
        served.load(Ordering::SeqCst),
        pushes.load(Ordering::SeqCst),
        "every push that said it pushed is served once"
    );
    assert_eq!(cell(a).hdr().pins(), 1, "every queue pin came back");
    assert!(!cell(a).hdr().queued(0));
    w.tab.remove_family(cell(a));
    w.tab.release::<Cell, _>(&*w, a);
    w.tab.release::<Cell, _>(&*w, a);
    finish(w.clone(), &[a]);
    assert_eq!(w.frees.load(Ordering::SeqCst), 1);
}

/// A family that dies while it is queued: hart 0 queues it, removes it and gives its own pins back; hart 1 serves the queue and gives the queue's pin
/// back. The cell is freed only after that, and once.
fn queued_death_model() {
    let w = world();
    let q = Arc::new(Queue::new());
    be(0);
    let (_tag, a) = make(&w);
    let consumer = {
        let (w, q) = (w.clone(), q.clone());
        thread::spawn(move || {
            be(1);
            let mut p = Private::new();
            let mut n = 0;
            for _ in 0..3 {
                // SAFETY: only this model's cells are pushed, all as queue 0 of a `Cell`.
                if let Some(got) = unsafe { p.pop::<Cell>(&q, 0) } {
                    // (the queue's pin: the cell is not freed, dead or not)
                    assert_eq!(cell(got).hdr().tag(), cell(a).hdr().tag());
                    w.tab.release::<Cell, _>(&*w, got);
                    n += 1;
                }
                thread::yield_now();
            }
            w.domain.advance();
            reclaim(&w);
            (p, n)
        })
    };
    assert!(q.push(cell(a), 0));
    w.tab.remove_family(cell(a));
    w.tab.release::<Cell, _>(&*w, a);
    w.tab.release::<Cell, _>(&*w, a);
    let (mut p, mut n) = consumer.join().unwrap();
    // SAFETY: as above.
    while let Some(got) = unsafe { p.pop::<Cell>(&q, 0) } {
        w.tab.release::<Cell, _>(&*w, got);
        n += 1;
    }
    assert_eq!(n, 1, "the family is served once, dead or not");
    finish(w.clone(), &[a]);
    assert_eq!(w.frees.load(Ordering::SeqCst), 1);
}

/// The scrub of the dead places (MLK3): hart 1 takes the queue whole and unlinks dead cells in place while hart 0 queues the family and kills it. Whatever the
/// interleaving, a final scrub (the next drain step) leaves the place given back exactly once, by the scrub or by a serve, and the cell is freed once.
fn scrub_death_model() {
    let w = world();
    let q = Arc::new(Queue::new());
    be(0);
    let (_tag, a) = make(&w);
    let scrubber = {
        let (w, q) = (w.clone(), q.clone());
        thread::spawn(move || {
            be(1);
            let mut p = Private::new();
            let mut n = 0;
            // SAFETY: only this model's cells are pushed, all as queue 0 of a `Cell`.
            unsafe {
                p.take_all::<Cell>(&q, 0);
                p.rotate_dead::<Cell>(0, 1, |got| {
                    w.tab.release::<Cell, _>(&*w, got);
                    n += 1;
                });
            }
            w.domain.advance();
            reclaim(&w);
            (p, n)
        })
    };
    assert!(q.push(cell(a), 0));
    w.tab.remove_family(cell(a));
    w.tab.release::<Cell, _>(&*w, a);
    w.tab.release::<Cell, _>(&*w, a);
    let (mut p, mut n) = scrubber.join().unwrap();
    // (the next drain step)
    // SAFETY: as above.
    unsafe {
        p.take_all::<Cell>(&q, 0);
        p.rotate_dead::<Cell>(0, 8, |got| {
            w.tab.release::<Cell, _>(&*w, got);
            n += 1;
        });
    }
    assert!(
        p.is_empty(),
        "a dead cell is left on the queue after the final scrub"
    );
    assert_eq!(n, 1, "the dead family's place is given back once");
    finish(w.clone(), &[a]);
    assert_eq!(w.frees.load(Ordering::SeqCst), 1);
}

/// The hint of a queue (MLK3 follow-up): a push raises it after the push; a consumer that finds the queue empty lowers it and then looks again
/// (`lower_and_look`). Whatever the interleaving, a family left on the queue unserved leaves the hint up.
fn hint_model() {
    let w = world();
    let q = Arc::new(Queue::new());
    let hint = Arc::new(AtomicBool::new(true));
    be(0);
    let (_tag, a) = make(&w);
    let consumer = {
        let (w, q, hint) = (w.clone(), q.clone(), hint.clone());
        thread::spawn(move || {
            be(1);
            let mut p = Private::new();
            // SAFETY: only this model's cells are pushed, all as queue 0 of a `Cell`.
            match unsafe { p.pop::<Cell>(&q, 0) } {
                Some(got) => w.tab.release::<Cell, _>(&*w, got),
                None => {
                    idle_look(&hint, &q, &AtomicUsize::new(0));
                }
            }
            p
        })
    };
    assert!(q.push_hinted(cell(a), 0, &hint));
    let p = consumer.join().unwrap();
    assert!(
        q.is_empty() && p.is_empty() || hint.load(Ordering::SeqCst),
        "a family is left on the queue with the hint down"
    );
    // (the family is left queued or served; either way its pins end with the model)
    let mut p = p;
    // SAFETY: as above.
    while let Some(got) = unsafe { p.pop::<Cell>(&q, 0) } {
        w.tab.release::<Cell, _>(&*w, got);
    }
    w.tab.remove_family(cell(a));
    w.tab.release::<Cell, _>(&*w, a);
    w.tab.release::<Cell, _>(&*w, a);
    finish(w.clone(), &[a]);
}

/// The dead places (MLK3 follow-up): a death while queued counts its places and raises the hint (`note_dead`); the consumer that lowers the hint and then
/// reads the count (`idle_look`) sees the death or leaves the hint up.
fn dead_hint_model() {
    let q = Arc::new(Queue::new());
    let hint = Arc::new(AtomicBool::new(true));
    let dead = Arc::new(AtomicUsize::new(0));
    let consumer = {
        let (q, hint, dead) = (q.clone(), hint.clone(), dead.clone());
        thread::spawn(move || idle_look(&hint, &q, &dead))
    };
    note_dead(&dead, 1, &hint);
    let seen = consumer.join().unwrap();
    assert!(
        seen == 1 || hint.load(Ordering::SeqCst),
        "a death was missed by the consumer and the hint is down"
    );
}

/// Schedules known to show a planted fault, run before the random search (as `slot_pool_concurrency.rs`'s).
#[cfg(shuttle)]
fn known_schedules(f: impl Fn() + Send + Sync + 'static, seeds: &[u64]) {
    let f = std::sync::Arc::new(f);
    for &seed in seeds {
        let f = f.clone();
        shuttle::check_random_with_seed(move || f(), seed, 1);
    }
}

fn explore(f: fn(), seeds: &[u64]) {
    #[cfg(loom)]
    {
        let mut b = loom::model::Builder::new();
        b.preemption_bound = Some(2);
        b.check(f);
        let _ = seeds;
    }
    #[cfg(shuttle)]
    {
        known_schedules(f, seeds);
        shuttle::check_pct(f, 5000, 3);
        shuttle::check_random(f, 5000);
    }
}

#[test]
fn a_lookup_racing_a_death_and_the_last_unpin_never_yields_a_freed_cell() {
    explore(lookup_model, &[8380693570377688510, 12737802279321710169]); // (`fault-famtab-free-early`)
}

#[test]
fn a_lookup_of_a_tag_that_came_round_finds_nothing_a_or_b() {
    explore(reused_tag_model, &[]); // (`fault-famtab-free-early`)
}

#[test]
fn a_family_pushed_from_two_harts_is_queued_once() {
    explore(
        queue_once_model,
        &[1094589907748763575, 8640759023293265454],
    ); // (`fault-famtab-queue-no-flag`)
}

#[test]
fn pushes_racing_a_consumer_are_each_served_once() {
    explore(queue_race_model, &[]);
}

#[test]
fn a_family_that_dies_queued_is_freed_after_its_queue_pin() {
    explore(queued_death_model, &[]);
}

#[test]
fn a_scrub_racing_a_death_gives_the_place_back_once() {
    explore(scrub_death_model, &[]);
}

#[test]
fn a_push_is_never_left_with_the_hint_down() {
    explore(hint_model, &[13546010370048916339, 10415959270096645451]); // (`fault-famtab-hint-order`)
}

#[test]
fn a_death_is_never_left_with_the_hint_down() {
    explore(dead_hint_model, &[2950157294733818679, 6968605247116859286]); // (`fault-famtab-hint-order`)
}
