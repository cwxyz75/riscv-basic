//! KSC6 (OD297 layer 4, the design note `docs/records/notes/2026-12-05-object-collection-design.md` section 5 and 6.5): the collector off callers' paths, as a
//! model over the real registry and the real `UserState` pass machinery (`collect_unit`, `help_unit`, `request_pass_after`, `room_step`).
//!
//! Actors, interleaved in a seeded random order against a graph that churns:
//!  * the **living** process (the kernel's table is its root set): makes channels and events, moves a handle through a channel, closes handles;
//!  * **garbage makers**: two channel ends that each sit in the other's queue (a cycle only a pass frees) with every handle closed;
//!  * **teardowns**: a dying table with a cycle in it, drained a slice at a time, then `request_pass_after` and over (it waits for nothing);
//!  * **creators**: a creating call against a cap that garbage can fill, with the room wait of the kernel's `syscall` loop (`Registry::room_step`, one
//!    `help_unit` a round);
//!  * the **collector**: `collect_unit`, one unit each turn it gets.
//!
//! The properties (each also a negative control, `fault-collect-restart` and `fault-collect-help-whole`, which `os-models` runs this file against):
//!  * a pass never restarts: the pass epoch is exactly the number of passes that began, whatever the graph did meanwhile;
//!  * a pass ends in a number of slices bounded by its graph at its start plus what was added during it, however hard the graph churns (no starvation);
//!  * a creator's round does at most one slice of its own, and a creation with room does no sweep work at all;
//!  * a creator answers its refusal only when a pass that began after its shortage has ended and freed nothing (or nothing has been dropped since a pass
//!    began), and then no object that was garbage when it first met the shortage is alive;
//!  * nothing reachable from the living table or a table not yet drained is ever freed (SW1).
use kcore::handle::HandleTable;
use kcore::ipc::{channel_create, channel_read, channel_write, event_create, Kobjs};
use kcore::object::{ObjId, Object, RoomStep, RoomWait, SweepStep};
use ksys::{Unit, UserState};
use std::collections::BTreeSet;

mod common;

struct Rng(u64);
impl Rng {
    fn below(&mut self, n: u64) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        (self.0 >> 11) % n
    }
}

/// One teardown: a table with a cycle in it that is drained a few handles a turn, then asks for its pass.
struct Dying {
    table: HandleTable,
    cycle: Vec<ObjId>,
    mark: Option<u64>,
    done: bool,
}

/// One creating call that was refused and waits.
struct Creator {
    wait: RoomWait,
    /// The garbage at the first refusal.
    garbage: Option<BTreeSet<ObjId>>,
    rounds: u32,
}

struct Model {
    us: UserState,
    /// The collector's state (OSP6: the in-flight pass, under the kernel's `Collector` lock).
    col: kcore::collect::Collector,
    /// The handles (in the kernel's table, the living process's roots) of garbage makers that have not closed them yet: their objects are reachable until they do.
    held: Vec<Vec<abi::Handle>>,
    dying: Vec<Dying>,
    creators: Vec<Creator>,
    /// Passes begun by any actor.
    begins: u64,
    /// The slices of the running pass so far, and the slot count its bound is made from.
    pass_slices: u64,
    budget: usize,
    answers: u32,
    waits: u32,
    passes_ended: u32,
    /// Events the living process hoards (never closes) up to this many handles: with enough of them the cap is full of live objects.
    hoard_to: usize,
}

/// Every object reachable from the roots (the kernel's table; `with_dying` also the tables of teardowns that have not finished draining, which are not roots
/// of a pass, as in the kernel (the teardown took the process out of the process table), but whose objects are held until the drain lets them go: not garbage yet).
fn reachable(m: &Model, with_dying: bool) -> BTreeSet<ObjId> {
    let mut seen = BTreeSet::new();
    let mut work: Vec<ObjId> = m.us.shared.ktable.with_table(|t| t.objects().collect());
    if with_dying {
        for d in &m.dying {
            if d.mark.is_none() {
                work.extend(d.table.objects());
            }
        }
    }
    while let Some(id) = work.pop() {
        if !seen.insert(id) {
            continue;
        }
        m.us.reg.with_obj(id, |obj| obj.held(&mut |r| work.push(r)));
    }
    seen
}

fn garbage(m: &Model) -> BTreeSet<ObjId> {
    let live: BTreeSet<ObjId> = m.us.reg.live_ids().iter().copied().collect();
    let r = reachable(m, true);
    live.difference(&r).copied().collect()
}

fn cycle(reg: &mut Kobjs, table: &mut HandleTable) -> Option<Vec<ObjId>> {
    let (a, b) = channel_create(reg, table).ok()?;
    let (c, d) = channel_create(reg, table).ok()?;
    let ids: Vec<ObjId> = table.objects().collect();
    // d travels to b's queue and b to d's: b and d hold each other
    channel_write(reg, table, a, b"", &[d]).ok()?;
    channel_write(reg, table, c, b"", &[b]).ok()?;
    Some(ids)
}

impl Model {
    fn new(cap: usize, budget: usize) -> Model {
        let us = UserState::new();
        us.reg.set_object_cap(cap);
        Model {
            us,
            col: kcore::collect::Collector::new(),
            held: Vec::new(),
            dying: Vec::new(),
            creators: Vec::new(),
            begins: 0,
            pass_slices: 0,
            budget,
            answers: 0,
            waits: 0,
            passes_ended: 0,
            hoard_to: 0,
        }
    }

    /// The bound on one pass's slices: its graph at the end (the slots it passed and the tables it scanned) over the budget, for marking, for freeing, and for the
    /// references the freeing left owed, with a few for the roots' own slices. Churn changes none of it.
    fn bound(&self) -> u64 {
        let slots = self.us.reg.slot_count() as u64
            + self.us.shared.ktable.with_table(|t| t.slot_count()) as u64;
        6 * slots / self.budget as u64 + 24
    }

    fn unit(&mut self, creator: bool) -> Unit {
        let before = self.col.slice_count();
        let was_active = self.us.reg.sweep_active();
        let u = if creator {
            self.us.help_unit(&mut self.col, self.budget)
        } else {
            self.us.collect_unit(&mut self.col, self.budget)
        };
        let did = self.col.slice_count() - before;
        if creator {
            assert!(
                did <= 1,
                "a creating call's round ran {did} slices of a pass"
            );
        }
        match u {
            Unit::Began => {
                assert!(!was_active, "a pass began while one ran");
                self.begins += 1;
                self.pass_slices = 0;
            }
            Unit::Slice(step) => {
                self.pass_slices += 1;
                assert!(
                    self.pass_slices <= self.bound(),
                    "a pass has run {} slices (bound {}) and has not ended: it is starved by the churn or restarted",
                    self.pass_slices,
                    self.bound()
                );
                if let SweepStep::Done(_) = step {
                    self.passes_ended += 1;
                }
            }
            Unit::Idle | Unit::Release => {}
            Unit::NeedKernel => panic!("the host world gives the unit its kernel roots"),
        }
        // a pass never restarts: the epoch is the number of passes that began
        assert_eq!(
            self.us.reg.sweep_epoch(),
            self.begins,
            "a pass restarted: the epoch moved without a pass beginning"
        );
        u
    }

    /// The creating call's trigger, as the kernel's `dispatch` makes it after a creation: asks, does no sweep work.
    fn after_create(&mut self) {
        let slices = self.col.slice_count();
        let epoch = self.us.reg.sweep_epoch();
        let _wake = self.us.reg.collect_due();
        assert_eq!(
            (slices, epoch),
            (self.col.slice_count(), self.us.reg.sweep_epoch()),
            "a trigger did sweep work"
        );
    }

    fn step(&mut self, rng: &mut Rng) {
        match rng.below(10) {
            // the living process works
            0 | 1 => {
                let slices = self.col.slice_count();
                let _ = event_create(
                    &mut kcore::ipc::Kobjs::new(&self.us.shared.reg, &mut self.us.sec),
                    &mut self.us.shared.ktable.lock(),
                );
                let made = channel_create(
                    &mut kcore::ipc::Kobjs::new(&self.us.shared.reg, &mut self.us.sec),
                    &mut self.us.shared.ktable.lock(),
                );
                if let Ok((x, y)) = made {
                    let other = self
                        .us
                        .shared
                        .ktable
                        .with_table(|t| t.handle_values().collect::<Vec<_>>())
                        .into_iter()
                        .find(|&h| h != x && h != y);
                    if let Some(h) = other {
                        let _ = channel_write(
                            &mut kcore::ipc::Kobjs::new(&self.us.shared.reg, &mut self.us.sec),
                            &mut self.us.shared.ktable.lock(),
                            x,
                            b"",
                            &[h],
                        );
                    }
                    let _ = channel_read(
                        &mut kcore::ipc::Kobjs::new(&self.us.shared.reg, &mut self.us.sec),
                        &mut self.us.shared.ktable.lock(),
                        y,
                        8,
                        4,
                    );
                }
                self.after_create();
                assert_eq!(
                    slices,
                    self.col.slice_count(),
                    "a creation with room did sweep work"
                );
                // some handles go
                let vals: Vec<_> = self
                    .us
                    .shared
                    .ktable
                    .with_table(|t| t.handle_values().collect::<Vec<_>>())
                    .into_iter()
                    .collect();
                if vals.len() > 12 {
                    for &h in vals.iter().take(8) {
                        let _ = self.us.shared.ktable.lock().close(
                            &mut kcore::ipc::Kobjs::new(&self.us.shared.reg, &mut self.us.sec),
                            h,
                        );
                    }
                }
            }
            // a garbage maker
            2 | 3 => {
                let before: BTreeSet<u64> = self
                    .us
                    .shared
                    .ktable
                    .with_table(|t| t.handle_values().collect::<Vec<_>>())
                    .into_iter()
                    .map(|h| h.0)
                    .collect();
                if cycle(
                    &mut kcore::ipc::Kobjs::new(&self.us.shared.reg, &mut self.us.sec),
                    &mut self.us.shared.ktable.lock(),
                )
                .is_some()
                {
                    self.after_create();
                    let mine: Vec<abi::Handle> = self
                        .us
                        .shared
                        .ktable
                        .with_table(|t| t.handle_values().collect::<Vec<_>>())
                        .into_iter()
                        .filter(|h| !before.contains(&h.0))
                        .collect();
                    self.held.push(mine);
                }
            }
            // a garbage maker lets go of its handles
            4 => {
                if self.us.shared.ktable.with_table(|t| t.len()) < self.hoard_to {
                    let _ = event_create(
                        &mut kcore::ipc::Kobjs::new(&self.us.shared.reg, &mut self.us.sec),
                        &mut self.us.shared.ktable.lock(),
                    );
                }
                if !self.held.is_empty() {
                    let i = rng.below(self.held.len() as u64) as usize;
                    for h in self.held.swap_remove(i) {
                        let _ = self.us.shared.ktable.lock().close(
                            &mut kcore::ipc::Kobjs::new(&self.us.shared.reg, &mut self.us.sec),
                            h,
                        );
                    }
                }
            }
            // a teardown starts
            5 => {
                if self.dying.len() < 6 {
                    let mut t = HandleTable::new(64);
                    let made = cycle(&mut self.us.objs(), &mut t);
                    if made.is_none() {
                        // (a table is never dropped with handles in it: what a failed setup made is let go, as a teardown would)
                        while !t.drain_some(&mut self.us.objs(), 8) {}
                    }
                    if let Some(ids) = made {
                        for _ in 0..3 {
                            let _ = event_create(&mut self.us.objs(), &mut t);
                        }
                        self.dying.push(Dying {
                            table: t,
                            cycle: ids,
                            mark: None,
                            done: false,
                        });
                    }
                }
            }
            // a teardown goes on: drain, then ask once and be over
            6 => {
                let n = self.dying.len();
                if n > 0 {
                    let i = rng.below(n as u64) as usize;
                    let d = &mut self.dying[i];
                    if d.mark.is_none() && d.table.drain_some(&mut self.us.objs(), 2) {
                        let mark = self.us.reg.sweep_epoch();
                        d.mark = Some(mark);
                        let _kick = self.us.reg.request_pass_after(mark);
                    }
                    // (a teardown is over once it asked; its cycle is checked when a pass that began after its drain has ended)
                    self.check_teardowns();
                }
            }
            // a creating call at a cap garbage may fill
            7 => {
                if self.creators.len() < 4 {
                    self.creators.push(Creator {
                        wait: RoomWait::new(),
                        garbage: None,
                        rounds: 0,
                    });
                }
                let n = self.creators.len();
                let i = rng.below(n as u64) as usize;
                self.creator_round(i);
            }
            // the collector
            _ => {
                // (the whole-graph sweep (MM10, the reference model the in-flight pass replaced) begins now and then, as the audit's does: it is stepped by the same
                // units, beside the churn, and never restarts either: negative control `fault-collect-restart`)
                if rng.below(6) == 0
                    && !self.col.pass.active()
                    && self.us.sweep_start(&mut self.col)
                {
                    self.begins += 1;
                    self.pass_slices = 0;
                }
                let _ = self.unit(false);
                self.check_teardowns();
            }
        }
        self.check_safety();
    }

    fn creator_round(&mut self, i: usize) {
        let slices = self.col.slice_count();
        let mut t = HandleTable::new(16);
        let r = channel_create(&mut self.us.objs(), &mut t);
        match r {
            Ok(_) => {
                assert_eq!(
                    slices,
                    self.col.slice_count(),
                    "a creation with room did sweep work"
                );
                self.after_create();
                // the call is done: its handles go
                while !t.drain_some(&mut self.us.objs(), 4) {}
                self.creators.swap_remove(i);
            }
            Err(_) => {
                let short = self.us.sec.take_short();
                assert!(
                    short,
                    "the cap refused a creation and no shortage was noted"
                );
                let g = garbage(self);
                let c = &mut self.creators[i];
                c.rounds += 1;
                assert!(c.rounds < 4000, "a creating call waited for 4000 rounds");
                let first = c.garbage.is_none();
                if first {
                    c.garbage = Some(g.clone());
                }
                let mut wait = c.wait;
                let step = self.us.reg.room_step(&mut wait, short);
                let c = &mut self.creators[i];
                c.wait = wait;
                match step {
                    RoomStep::Wait => {
                        self.waits += 1;
                        let _ = self.unit(true);
                    }
                    RoomStep::Answer => {
                        // the refusal stands: nothing that was garbage when the call first met the shortage is left for a pass to free
                        let first_garbage = c.garbage.take().unwrap_or_default();
                        let live: BTreeSet<ObjId> =
                            self.us.reg.live_ids().iter().copied().collect();
                        let left: Vec<_> = first_garbage.intersection(&live).collect();
                        assert!(
                            left.is_empty(),
                            "a creating call was refused while {} objects that were garbage when it first met the shortage are alive",
                            left.len()
                        );
                        // (and the pass that covered it freed nothing, or nothing is garbage at all: a refusal never stands over garbage that a pass would free)
                        let leftover = garbage(self);
                        assert!(
                            self.us.reg.last_freed() == 0 || leftover.is_empty(),
                            "a creating call was refused after a pass that freed {} objects, with {} garbage objects alive",
                            self.us.reg.last_freed(),
                            leftover.len()
                        );
                        self.answers += 1;
                        self.creators.swap_remove(i);
                    }
                }
            }
        }
    }

    /// A teardown whose pass has come: a pass that began after its drain ended, so its cycle is gone.
    fn check_teardowns(&mut self) {
        let epoch = self.us.reg.sweep_epoch();
        let active = self.us.reg.sweep_active();
        for d in &mut self.dying {
            if let Some(mark) = d.mark {
                if !d.done && epoch > mark && !active {
                    for &id in &d.cycle {
                        assert!(
                            !self.us.reg.is_alive(id),
                            "a pass began after the drain and ended, but the cycle {id:?} is alive"
                        );
                    }
                    d.done = true;
                }
            }
        }
    }

    fn check_safety(&self) {
        for id in reachable(self, false) {
            assert!(
                self.us.reg.is_alive(id),
                "a reachable object {id:?} was freed"
            );
        }
    }

    /// With the churn over and the garbage collected, the cap is filled with live objects: creating calls are then refused, after a pass that freed nothing.
    fn fill_and_refuse(&mut self, rng: &mut Rng) {
        let _ = self.us.reg.want_pass();
        while kcore::ipc::Kobjs::new(&self.us.shared.reg, &mut self.us.sec).sweep_active()
            || kcore::ipc::Kobjs::new(&self.us.shared.reg, &mut self.us.sec).pass_wanted()
        {
            let _ = self.unit(false);
        }
        while event_create(
            &mut kcore::ipc::Kobjs::new(&self.us.shared.reg, &mut self.us.sec),
            &mut self.us.shared.ktable.lock(),
        )
        .is_ok()
        {}
        let _ = kcore::ipc::Kobjs::new(&self.us.shared.reg, &mut self.us.sec).take_short();
        let before = self.answers;
        for _ in 0..2 {
            self.creators.push(Creator {
                wait: RoomWait::new(),
                garbage: None,
                rounds: 0,
            });
        }
        self.settle(rng);
        assert_eq!(
            self.answers - before,
            2,
            "creating calls at a cap full of live objects were not both refused"
        );
        assert!(self.us.reg.live() >= self.us.reg.cap() - 2);
    }

    /// The system's end: every creator answered or served, every pass ended, and each teardown's cycle is gone.
    fn settle(&mut self, rng: &mut Rng) {
        for _ in 0..200_000 {
            if self.creators.is_empty() && !self.us.reg.sweep_active() && !self.us.reg.pass_wanted()
            {
                break;
            }
            // (no churn now: only creators and the collector)
            if !self.creators.is_empty() && rng.below(2) == 0 {
                let i = rng.below(self.creators.len() as u64) as usize;
                self.creator_round(i);
            } else {
                let _ = self.unit(false);
            }
            self.check_safety();
        }
        assert!(self.creators.is_empty(), "a creator never got its answer");
        for d in &mut self.dying {
            if d.mark.is_some() {
                assert!(
                    !self.us.reg.sweep_active() && !self.us.reg.pass_wanted(),
                    "a pass is still asked for or running"
                );
            }
        }
        self.check_teardowns();
        for d in &self.dying {
            if d.mark.is_some() {
                assert!(d.done, "a teardown that asked was never covered");
            }
        }
    }
}

#[test]
fn passes_finish_never_restart_and_creators_are_answered_under_churn() {
    let mut total_passes = 0;
    let mut total_answers = 0;
    let mut total_waits = 0;
    // (Miri runs a few seeds: the checks are the same, the soak tier's time is not)
    let seeds: u64 = if cfg!(miri) { 4 } else { 60 };
    for seed in 1..=seeds {
        let mut rng = Rng(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1);
        let cap = 60 + (seed as usize % 5) * 12;
        let budget = [3usize, 8, 16][(seed % 3) as usize];
        let mut m = Model::new(cap, budget);
        // (every fourth run has the living process hoard handles until the cap is nearly all live objects)
        m.hoard_to = if seed % 4 == 0 { cap - 10 } else { 0 };
        for _ in 0..600 {
            m.step(&mut rng);
        }
        m.settle(&mut rng);
        m.fill_and_refuse(&mut rng);
        total_passes += m.passes_ended;
        total_answers += m.answers;
        total_waits += m.waits;
    }
    // the runs mean something: passes ran, and creators were refused
    if cfg!(miri) {
        return;
    }
    assert!(total_passes > 100, "only {total_passes} passes ended");
    assert!(
        total_waits > 50 && total_answers > 3,
        "only {total_waits} rounds waited and {total_answers} creating calls were refused: the cap is not met"
    );
}

/// A creating call short of room that finds garbage is served after a pass, and one that finds none is refused only after a pass that freed nothing: the
/// two sides of "answers QUOTA or NO_MEMORY only when a pass that began after its shortage finished and freed nothing".
#[test]
fn a_refusal_waits_for_a_pass_that_began_after_it_and_stands_when_that_pass_frees_nothing() {
    // garbage fills the cap: the call is served once the pass has run
    let mut m = Model::new(24, 4);
    let mut t = HandleTable::new(64);
    let mut made = 0;
    while cycle(&mut m.us.objs(), &mut t).is_some() {
        made += 1;
        if made > 100 {
            break;
        }
    }
    while !t.drain_some(&mut m.us.objs(), 8) {}
    assert!(made > 1, "the cap holds some cycles");
    let mut wait = RoomWait::new();
    let mut tries = 0;
    let served = loop {
        let mut t2 = HandleTable::new(8);
        match channel_create(&mut m.us.objs(), &mut t2) {
            Ok(_) => break true,
            Err(_) => {
                let short = m.us.sec.take_short();
                match m.us.reg.room_step(&mut wait, short) {
                    RoomStep::Answer => break false,
                    RoomStep::Wait => {
                        let _ = m.unit(true);
                    }
                }
            }
        }
        tries += 1;
        assert!(tries < 10_000, "no answer");
    };
    assert!(served, "the garbage was there for the pass to free");
    // live objects fill the cap: the pass frees nothing and the refusal stands
    let mut m = Model::new(24, 4);
    let mut keep = HandleTable::new(64);
    while channel_create(&mut m.us.objs(), &mut keep).is_ok() {}
    let _ = m.us.sec.take_short();
    let mut wait = RoomWait::new();
    let mut rounds = 0;
    let mut t2 = HandleTable::new(8);
    loop {
        assert!(channel_create(&mut m.us.objs(), &mut t2).is_err());
        let short = m.us.sec.take_short();
        match m.us.reg.room_step(&mut wait, short) {
            RoomStep::Answer => break,
            RoomStep::Wait => {
                let _ = m.unit(true);
            }
        }
        rounds += 1;
        assert!(rounds < 10_000, "no answer");
    }
    // (the refusal was made after a pass; with nothing dropped since, a second refusal is answered at once, with no pass)
    let epoch = m.us.reg.sweep_epoch();
    assert!(channel_create(&mut m.us.objs(), &mut t2).is_err());
    let short = m.us.sec.take_short();
    assert_eq!(
        m.us.reg.room_step(&mut RoomWait::new(), short),
        RoomStep::Answer
    );
    assert_eq!(m.us.reg.sweep_epoch(), epoch);
}

/// A pass that freed something and a retry that fails again (another thread took the room and made garbage of it) is not a refusal: the call waits for the pass
/// that began after that, and is served by it.
#[test]
fn a_retry_that_fails_after_a_pass_that_freed_something_waits_for_one_more() {
    let mut m = Model::new(24, 4);
    let mut t = HandleTable::new(64);
    let mut keep = HandleTable::new(64);
    while cycle(&mut m.us.objs(), &mut t).is_some() {}
    while !t.drain_some(&mut m.us.objs(), 8) {}
    // (what the cycles' other ends freed is taken by live objects: no room, and the two ends of every cycle are garbage)
    while event_create(&mut m.us.objs(), &mut keep).is_ok() {}
    let mut wait = RoomWait::new();
    let mut t2 = HandleTable::new(8);
    assert!(channel_create(&mut m.us.objs(), &mut t2).is_err());
    let short = m.us.sec.take_short();
    assert_eq!(m.us.reg.room_step(&mut wait, short), RoomStep::Wait);
    // the pass runs to its end (in the call's rounds) and frees the first garbage
    let ended = m.passes_ended;
    while m.passes_ended == ended {
        let _ = m.unit(true);
    }
    assert!(
        m.us.reg.last_freed() > 0,
        "the first pass freed the garbage"
    );
    // another thread takes the room and makes garbage of it
    let mut thief = HandleTable::new(64);
    while cycle(&mut m.us.objs(), &mut thief).is_some() {}
    while !thief.drain_some(&mut m.us.objs(), 8) {}
    while event_create(&mut m.us.objs(), &mut keep).is_ok() {}
    // the retry fails again: the call is not answered, it waits for a pass that began after the thief's garbage
    assert!(channel_create(&mut m.us.objs(), &mut t2).is_err());
    let short = m.us.sec.take_short();
    assert_eq!(
        m.us.reg.room_step(&mut wait, short),
        RoomStep::Wait,
        "a refusal stood over garbage a pass would free"
    );
    let mut tries = 0;
    loop {
        match channel_create(&mut m.us.objs(), &mut t2) {
            Ok(_) => break,
            Err(_) => {
                let short = m.us.sec.take_short();
                assert_eq!(m.us.reg.room_step(&mut wait, short), RoomStep::Wait);
                let _ = m.unit(true);
            }
        }
        tries += 1;
        assert!(tries < 10_000, "no answer");
    }
}

/// Other threads that take every slot a pass frees and make garbage of it do not hold a refusal for ever: it stands after `ROOM_PASSES` covering passes.
#[test]
fn a_thief_that_never_stops_does_not_hold_a_refusal_for_ever() {
    let mut m = Model::new(24, 4);
    let mut t = HandleTable::new(64);
    let mut keep = HandleTable::new(64);
    while cycle(&mut m.us.objs(), &mut t).is_some() {}
    while !t.drain_some(&mut m.us.objs(), 8) {}
    while event_create(&mut m.us.objs(), &mut keep).is_ok() {}
    let mut wait = RoomWait::new();
    let mut t2 = HandleTable::new(8);
    let mut passes = 0;
    loop {
        assert!(channel_create(&mut m.us.objs(), &mut t2).is_err());
        let short = m.us.sec.take_short();
        match m.us.reg.room_step(&mut wait, short) {
            RoomStep::Answer => break,
            RoomStep::Wait => {
                let ended = m.passes_ended;
                while m.passes_ended == ended {
                    let _ = m.unit(true);
                }
                passes += 1;
                assert!(passes <= 4, "the refusal was held through {passes} passes");
                // (a thief takes the room the pass made and makes garbage of it again)
                let mut thief = HandleTable::new(64);
                while cycle(&mut m.us.objs(), &mut thief).is_some() {}
                while !thief.drain_some(&mut m.us.objs(), 8) {}
                while event_create(&mut m.us.objs(), &mut keep).is_ok() {}
            }
        }
    }
    assert!(passes >= 1);
}

/// The threshold asks and nothing else does: cycles are made and let go with the creating calls' trigger and a collector that gets a unit now and then, with
/// the cap far away. The garbage stays within a constant factor of the live set (OD37), so the trigger woke the collector, and the passes ran in slices without
/// a call running one.
#[test]
fn the_threshold_asks_and_the_collector_keeps_the_garbage_bounded() {
    let mut m = Model::new(100_000, 16);
    let mut most_live = 0;
    // (garbage that outruns the collector is "overdue", which lifts the thread's priority in the kernel; with no unit run at all it must become so)
    {
        let mut n = 0;
        while !kcore::ipc::Kobjs::new(&m.us.shared.reg, &mut m.us.sec).overdue() && n < 400 {
            let before: BTreeSet<u64> =
                m.us.shared
                    .ktable
                    .with_table(|t| t.handle_values().collect::<Vec<_>>())
                    .into_iter()
                    .map(|h| h.0)
                    .collect();
            if cycle(
                &mut kcore::ipc::Kobjs::new(&m.us.shared.reg, &mut m.us.sec),
                &mut m.us.shared.ktable.lock(),
            )
            .is_some()
            {
                m.after_create();
                let mine: Vec<abi::Handle> =
                    m.us.shared
                        .ktable
                        .with_table(|t| t.handle_values().collect::<Vec<_>>())
                        .into_iter()
                        .filter(|h| !before.contains(&h.0))
                        .collect();
                for h in mine {
                    let _ = m.us.shared.ktable.lock().close(
                        &mut kcore::ipc::Kobjs::new(&m.us.shared.reg, &mut m.us.sec),
                        h,
                    );
                }
            }
            n += 1;
        }
        assert!(
            m.us.reg.overdue(),
            "400 cycles with no collector unit were never overdue"
        );
        while m.us.reg.sweep_active() || m.us.reg.pass_wanted() {
            let _ = m.unit(false);
        }
        assert!(
            !m.us.reg.overdue(),
            "a pass ended and the count is still overdue"
        );
    }
    for _ in 0..(if cfg!(miri) { 400u32 } else { 4000 }) {
        let before: BTreeSet<u64> =
            m.us.shared
                .ktable
                .with_table(|t| t.handle_values().collect::<Vec<_>>())
                .into_iter()
                .map(|h| h.0)
                .collect();
        if cycle(
            &mut kcore::ipc::Kobjs::new(&m.us.shared.reg, &mut m.us.sec),
            &mut m.us.shared.ktable.lock(),
        )
        .is_some()
        {
            m.after_create();
            let mine: Vec<abi::Handle> =
                m.us.shared
                    .ktable
                    .with_table(|t| t.handle_values().collect::<Vec<_>>())
                    .into_iter()
                    .filter(|h| !before.contains(&h.0))
                    .collect();
            for h in mine {
                let _ = m.us.shared.ktable.lock().close(
                    &mut kcore::ipc::Kobjs::new(&m.us.shared.reg, &mut m.us.sec),
                    h,
                );
            }
        }
        // (the collector gets a unit for every cycle, which is slower than the makers by the pass's own length: a slice covers 16 objects of a cycle's four)
        let _ = m.unit(false);
        most_live = most_live.max(m.us.reg.live());
    }
    assert!(m.passes_ended >= 3, "only {} passes ended", m.passes_ended);
    // (OSP6: a cycle leaves two objects, both in flight, which is what the trigger counts; a pass of N of them takes about 4N/16 units, in which 4N/16
    // more cycles are let go, and the mark resets to twice what is in flight when it ends: the live set settles near 1,500, and 1,600 is its bound)
    assert!(
        most_live < 1_600 || cfg!(miri),
        "{most_live} objects were live at the most: the garbage was not bounded by the threshold (16,000 were made)"
    );
}

/// A refusal that is not for room (a full handle table) is answered at once, with no pass.
/// OSP6's liveness (OD297 layer 3): the trigger counts what is in flight, not what is live. With 6,000 live objects held (events, none in flight) and cycles
/// let go beside them, a pass is asked for once the cycles' objects in flight pass the threshold, so the garbage stays near the threshold whatever the live
/// set is. Negative control: `fault-collect-live-trigger` (KSC6's trigger, on the live objects: its mark is twice the live set, so thousands of garbage
/// objects pile up before a pass is asked for).
#[test]
fn many_live_objects_do_not_hold_back_the_collection_of_cycles() {
    const HELD: usize = 6_000;
    let mut m = Model::new(100_000, 16);
    let mut keep = HandleTable::new(HELD + 8);
    for _ in 0..HELD {
        event_create(&mut m.us.objs(), &mut keep).unwrap();
        m.after_create();
    }
    // (any pass the events asked for under the control runs out, which puts its mark at twice the live set)
    while m.us.reg.sweep_active() || m.us.reg.pass_wanted() {
        let _ = m.unit(false);
    }
    let base = m.us.reg.live();
    let mut most = 0;
    for _ in 0..(if cfg!(miri) { 400u32 } else { 4000 }) {
        let before: BTreeSet<u64> =
            m.us.shared
                .ktable
                .with_table(|t| t.handle_values().collect::<Vec<_>>())
                .into_iter()
                .map(|h| h.0)
                .collect();
        if cycle(
            &mut kcore::ipc::Kobjs::new(&m.us.shared.reg, &mut m.us.sec),
            &mut m.us.shared.ktable.lock(),
        )
        .is_some()
        {
            m.after_create();
            let mine: Vec<abi::Handle> =
                m.us.shared
                    .ktable
                    .with_table(|t| t.handle_values().collect::<Vec<_>>())
                    .into_iter()
                    .filter(|h| !before.contains(&h.0))
                    .collect();
            for h in mine {
                let _ = m.us.shared.ktable.lock().close(
                    &mut kcore::ipc::Kobjs::new(&m.us.shared.reg, &mut m.us.sec),
                    h,
                );
            }
        }
        let _ = m.unit(false);
        most = most.max(m.us.reg.live().saturating_sub(base));
    }
    // (the bound of the test above, which has no live set: the live objects change nothing)
    assert!(
        most < 1_600 || cfg!(miri),
        "{most} garbage objects beside {HELD} live ones: the trigger waited for the live set"
    );
    assert!(m.passes_ended >= 3, "only {} passes ended", m.passes_ended);
    while !keep.drain_some(&mut m.us.objs(), 64) {}
}

#[test]
fn a_full_handle_table_is_answered_at_once() {
    let mut m = Model::new(1000, 4);
    let mut t = HandleTable::new(2);
    let _ = channel_create(&mut m.us.objs(), &mut t).unwrap();
    assert!(channel_create(&mut m.us.objs(), &mut t).is_err());
    let short = m.us.sec.take_short();
    assert!(!short);
    assert_eq!(
        m.us.reg.room_step(&mut RoomWait::new(), short),
        RoomStep::Answer
    );
    assert_eq!(m.us.reg.sweep_epoch(), 0);
    assert!(!m.us.reg.pass_wanted());
}

// ---- SFU7 (OD306): memory pressure is a trigger, and the five calls that answer at once ask on a refusal ----------------------------------------------------

use abi::status::Status;
use abi::syscall as nr;
use kcore::object::Ask;
use kcore::pressure::Level;

/// A model in which garbage may exist: a cycle was made and its handles closed (the events a pass has not seen), with no pass begun.
fn with_garbage() -> Model {
    let mut m = Model::new(100_000, 16);
    let before: BTreeSet<u64> =
        m.us.shared
            .ktable
            .with_table(|t| t.handle_values().collect::<Vec<_>>())
            .into_iter()
            .map(|h| h.0)
            .collect();
    cycle(
        &mut kcore::ipc::Kobjs::new(&m.us.shared.reg, &mut m.us.sec),
        &mut m.us.shared.ktable.lock(),
    )
    .unwrap();
    let mine: Vec<abi::Handle> =
        m.us.shared
            .ktable
            .with_table(|t| t.handle_values().collect::<Vec<_>>())
            .into_iter()
            .filter(|h| !before.contains(&h.0))
            .collect();
    for h in mine {
        let _ = m.us.shared.ktable.lock().close(
            &mut kcore::ipc::Kobjs::new(&m.us.shared.reg, &mut m.us.sec),
            h,
        );
    }
    assert!(kcore::ipc::Kobjs::new(&m.us.shared.reg, &mut m.us.sec).garbage_possible());
    assert!(!m.us.reg.pass_wanted() && !m.us.reg.sweep_active());
    assert!(
        !m.us.reg.overdue(),
        "the count is under the mark: the object-count trigger has nothing to say"
    );
    m
}

/// Run the collector until it is idle.
fn settle(m: &mut Model) {
    while m.us.reg.sweep_active() || m.us.reg.pass_wanted() || m.us.sec.dying().pending() {
        let _ = m.unit(false);
    }
}

/// SFU7 for a close (OSP5): the pressure trigger is the full path's for every call, a close too (a reference dropped is an event that can make garbage),
/// and the quiet path has no registry to ask with, so a close at LOW or CRITICAL is the full path's (`hot::pressure_allows`, which the kernel's `close_hot`
/// asks before anything changed, as `create_hot` does): there, the close's event makes the trigger ask for a pass that it had nothing to ask for before.
#[test]
fn a_close_under_memory_pressure_is_the_full_paths_and_asks_for_a_pass() {
    use kcore::ipc::hot;
    assert!(hot::pressure_allows(Level::Normal));
    assert!(!hot::pressure_allows(Level::Low));
    assert!(!hot::pressure_allows(Level::Critical));
    let mut m = with_garbage();
    settle(&mut m);
    let e = event_create(
        &mut kcore::ipc::Kobjs::new(&m.us.shared.reg, &mut m.us.sec),
        &mut m.us.shared.ktable.lock(),
    )
    .unwrap();
    let d =
        m.us.shared
            .ktable
            .lock()
            .duplicate(
                &mut kcore::ipc::Kobjs::new(&m.us.shared.reg, &mut m.us.sec),
                e,
                abi::rights::Rights::SAME,
            )
            .unwrap();
    // (a pass that begins after the duplicate: what came before the close is covered)
    m.us.reg.want_pass();
    settle(&mut m);
    assert!(!m.us.reg.garbage_possible(), "the pass saw every event");
    for level in [Level::Low, Level::Critical] {
        assert_eq!(
            m.us.reg.on_pressure(level),
            Ask::default(),
            "{level:?} before the close"
        );
    }
    // the full path's close of one handle of two: the object lives on, its reference went
    m.us.shared
        .ktable
        .lock()
        .close(
            &mut kcore::ipc::Kobjs::new(&m.us.shared.reg, &mut m.us.sec),
            d,
        )
        .unwrap();
    assert!(
        kcore::ipc::Kobjs::new(&m.us.shared.reg, &mut m.us.sec).garbage_possible(),
        "a close is an event that can make garbage"
    );
    assert_eq!(
        m.us.reg.on_pressure(Level::Low),
        Ask {
            wake: true,
            lift: false
        },
        "the close's section at LOW asks for a pass"
    );
    assert!(kcore::ipc::Kobjs::new(&m.us.shared.reg, &mut m.us.sec).pass_wanted());
    settle(&mut m);
    m.us.shared
        .ktable
        .lock()
        .close(
            &mut kcore::ipc::Kobjs::new(&m.us.shared.reg, &mut m.us.sec),
            e,
        )
        .unwrap();
    settle(&mut m);
}

/// The pressure level is a trigger (decision 1): LOW asks, CRITICAL asks and lifts, NORMAL does neither, and none of them does sweep work or asks twice or asks
/// when no event came after the latest pass began (nothing to collect: a machine that stays short of memory does not keep the collector running).
#[test]
fn memory_pressure_asks_for_a_pass_and_critical_lifts_the_collector() {
    // NORMAL: nothing, with garbage there
    let mut m = with_garbage();
    assert_eq!(m.us.reg.on_pressure(Level::Normal), Ask::default());
    assert!(!m.us.reg.pass_wanted());
    // LOW: asks (wake once), does not lift
    let (slices, epoch) = (m.col.slice_count(), m.us.reg.sweep_epoch());
    assert_eq!(
        m.us.reg.on_pressure(Level::Low),
        Ask {
            wake: true,
            lift: false
        }
    );
    assert!(m.us.reg.pass_wanted());
    assert_eq!(
        m.us.reg.on_pressure(Level::Low),
        Ask::default(),
        "the request is already made: no second wake"
    );
    assert_eq!(
        (slices, epoch),
        (m.col.slice_count(), m.us.reg.sweep_epoch()),
        "the trigger did sweep work"
    );
    // CRITICAL: asks (already asked: no new wake) and lifts
    assert_eq!(
        m.us.reg.on_pressure(Level::Critical),
        Ask {
            wake: false,
            lift: true
        }
    );
    settle(&mut m);
    assert!(!m.us.reg.garbage_possible(), "the pass saw every event");
    // nothing was dropped since: CRITICAL has nothing to ask for
    for level in [Level::Low, Level::Critical] {
        assert_eq!(
            m.us.reg.on_pressure(level),
            Ask::default(),
            "{level:?} with no garbage possible"
        );
    }
    assert!(!m.us.reg.pass_wanted());
    // CRITICAL on a fresh garbage: asks and lifts at once
    let mut m = with_garbage();
    assert_eq!(
        m.us.reg.on_pressure(Level::Critical),
        Ask {
            wake: true,
            lift: true
        }
    );
    assert!(m.us.reg.lift_wanted(Level::Critical));
    assert!(
        m.us.reg.lift_wanted(Level::Low),
        "the lift asked for holds until the pass ends, whatever the level does"
    );
    // the pass the ask began is the collector's, a slice at a time, and it ends (the lift ends with it in the kernel)
    let mut slices = 0;
    while m.us.reg.sweep_active() || m.us.reg.pass_wanted() {
        let _ = m.unit(false);
        slices += 1;
        assert!(slices < 100);
    }
    assert!(m.us.reg.last_freed() > 0, "the cycle was freed");
    assert!(
        !m.us.reg.lift_wanted(Level::Low),
        "the lift ended with the pass"
    );
}

/// An event with nothing to free: a pair, one end closed while the other is held.
fn idle_event(m: &mut Model) {
    let h = event_create(
        &mut kcore::ipc::Kobjs::new(&m.us.shared.reg, &mut m.us.sec),
        &mut m.us.shared.ktable.lock(),
    )
    .unwrap();
    let d =
        m.us.shared
            .ktable
            .lock()
            .duplicate(
                &mut kcore::ipc::Kobjs::new(&m.us.shared.reg, &mut m.us.sec),
                h,
                abi::rights::Rights::SAME,
            )
            .unwrap();
    let _ = m.us.shared.ktable.lock().close(
        &mut kcore::ipc::Kobjs::new(&m.us.shared.reg, &mut m.us.sec),
        d,
    );
    // (a reference dropped while the object lives on)
}

/// The lift a refusal asks for lasts until a pass that began after the request has ended (not one unit of it); a refusal while a pass is already running lifts too,
/// and wakes nobody (that pass began before the refusal's garbage was made, so the next is wanted); a pass that frees nothing earns no lift for the next ask, which
/// still asks (a program that refuses itself over and over cannot hold the collector up).
#[test]
fn a_refusals_lift_lasts_the_pass_and_an_unproductive_pass_earns_none() {
    let mut m = with_garbage();
    // (OSP6: a pass over the two objects in flight is short; a unit of one object makes it several, so the lift is seen across them)
    m.budget = 1;
    assert_eq!(
        m.us.reg.on_refusal(),
        Ask {
            wake: true,
            lift: true
        }
    );
    let mut units = 0;
    while m.us.reg.sweep_active() || m.us.reg.pass_wanted() {
        assert!(
            m.us.reg.lift_wanted(Level::Normal),
            "lowered before the pass ended (unit {units})"
        );
        let _ = m.unit(false);
        units += 1;
    }
    assert!(units > 2);
    assert!(
        !m.us.reg.lift_wanted(Level::Normal),
        "the lift ended with the pass"
    );
    // a refusal while a pass runs
    let mut m = with_garbage();
    m.us.reg.want_pass();
    let _ = m.unit(false);
    assert!(m.us.reg.sweep_active() && !m.us.reg.garbage_possible());
    assert_eq!(
        m.us.reg.on_refusal(),
        Ask {
            wake: false,
            lift: true
        },
        "the running pass is hurried"
    );
    settle(&mut m);
    // unproductive: a pass that frees nothing
    idle_event(&mut m);
    m.us.reg.want_pass();
    settle(&mut m);
    assert_eq!(m.us.reg.last_freed(), 0);
    idle_event(&mut m);
    assert_eq!(
        m.us.reg.on_refusal(),
        Ask {
            wake: true,
            lift: false
        }
    );
    assert!(!kcore::ipc::Kobjs::new(&m.us.shared.reg, &mut m.us.sec).lift_wanted(Level::Normal));
    // a pass that frees something earns it back
    let before: BTreeSet<u64> =
        m.us.shared
            .ktable
            .with_table(|t| t.handle_values().collect::<Vec<_>>())
            .into_iter()
            .map(|h| h.0)
            .collect();
    cycle(
        &mut kcore::ipc::Kobjs::new(&m.us.shared.reg, &mut m.us.sec),
        &mut m.us.shared.ktable.lock(),
    )
    .unwrap();
    let mine: Vec<abi::Handle> =
        m.us.shared
            .ktable
            .with_table(|t| t.handle_values().collect::<Vec<_>>())
            .into_iter()
            .filter(|h| !before.contains(&h.0))
            .collect();
    for h in mine {
        let _ = m.us.shared.ktable.lock().close(
            &mut kcore::ipc::Kobjs::new(&m.us.shared.reg, &mut m.us.sec),
            h,
        );
    }
    settle(&mut m);
    assert!(m.us.reg.last_freed() > 0);
    idle_event(&mut m);
    assert_eq!(
        m.us.reg.on_refusal(),
        Ask {
            wake: true,
            lift: true
        }
    );
}

/// A refusal of each of the six calls asks and lifts, in the section that refused it, and does no sweep work; any other call, and any other status, does not
/// (decision 2). The three calls the host can run (`vmo_create`, `job_create` and `channel_write`) are refused for real, the other two (`process_create` and
/// `thread_spawn` are the kernel's: the process table) by the status they answer.
#[test]
fn a_refusal_of_each_of_the_five_calls_asks_and_lifts() {
    use kcore::job::{JobId, Limits};
    let asks = |m: &mut Model, n: usize, status: Option<Status>| {
        ksys::ask_on_refusal(m.us.reg.shared(), n, status)
    };
    let yes = Ask {
        wake: true,
        lift: true,
    };
    // the six, by name
    assert_eq!(
        ksys::ASK_ON_REFUSAL,
        [
            nr::VMO_CREATE,
            nr::PROCESS_CREATE,
            nr::THREAD_SPAWN,
            nr::JOB_CREATE,
            nr::CHANNEL_WRITE,
            nr::CHANNEL_REPLY
        ]
    );
    for n in ksys::ASK_ON_REFUSAL {
        for status in [Status::Quota, Status::NoMemory] {
            let mut m = with_garbage();
            let (slices, epoch) = (m.col.slice_count(), m.us.reg.sweep_epoch());
            assert_eq!(
                asks(&mut m, n, Some(status)),
                yes,
                "call {n} refused with {status:?}"
            );
            assert!(
                m.us.reg.pass_wanted(),
                "the wanted flag is set in the section"
            );
            assert_eq!(
                (slices, epoch),
                (m.col.slice_count(), m.us.reg.sweep_epoch()),
                "the refusal ran no pass and no slice"
            );
            // a second refusal while the first request stands: lifts again (idempotent), wakes nobody twice
            assert_eq!(
                asks(&mut m, n, Some(status)),
                Ask {
                    wake: false,
                    lift: true
                }
            );
        }
        // other statuses and a success: nothing
        for status in [
            None,
            Some(Status::BadHandle),
            Some(Status::ShouldWait),
            Some(Status::AccessDenied),
        ] {
            let mut m = with_garbage();
            assert_eq!(
                asks(&mut m, n, status),
                Ask::default(),
                "call {n}, {status:?}"
            );
            assert!(!m.us.reg.pass_wanted());
        }
        // with nothing to collect the refusal stands without a pass
        let mut m = with_garbage();
        m.us.reg.want_pass();
        settle(&mut m);
        assert!(!m.us.reg.garbage_possible());
        assert_eq!(
            asks(&mut m, n, Some(Status::Quota)),
            Ask::default(),
            "call {n} with no garbage possible"
        );
        assert!(!m.us.reg.pass_wanted());
    }
    // a call outside the six asks for nothing, whatever it answers (the six of KSC6 wait instead; `handle_duplicate` is neither)
    let mut m = with_garbage();
    for n in [
        nr::CHANNEL_CREATE,
        nr::HANDLE_DUPLICATE,
        nr::VMO_CREATE_CHILD,
        nr::CHANNEL_READ,
    ] {
        assert_eq!(
            asks(&mut m, n, Some(Status::Quota)),
            Ask::default(),
            "call {n}"
        );
    }
    assert!(!m.us.reg.pass_wanted());

    // the three the host can run, refused for real by a job at its limits (the status is the call's own), then the decision over that status
    let mut w = common::world();
    let job = w
        .jobs
        .create(
            JobId::ROOT,
            Limits {
                pages: 0,
                jobs: 0,
                ..Limits::UNLIMITED
            },
        )
        .unwrap();
    w.job = job;
    // (JBO1: the job's object counts in its parent's `direct`, as `job_create`'s admission counts it)
    kcore::ipc::job_direct_up(&mut w.objs.cx(), w.jobs.heads(), JobId::ROOT).unwrap();
    let job_h = {
        let mut q = kcore::ipc::Quota::new(&mut w.jobs, kcore::job::Payer::unpoliced(JobId::ROOT));
        kcore::ipc::job_object_create(
            &mut w.objs.cx(),
            &mut w.handles,
            job,
            abi::rights::Rights::JOB,
            &mut q,
        )
        .unwrap()
        .0
    };
    let record: Vec<u8> = [u64::MAX; 6]
        .iter()
        .chain(&[0, u64::MAX])
        .flat_map(|v| v.to_le_bytes())
        .collect();
    w.poke(common::BASE, &record);
    // (a job of its own for the channel: the queue meter is the job's `ipc_bytes`)
    let metered = w
        .jobs
        .create(
            JobId::ROOT,
            Limits {
                ipc_bytes: 64,
                ..Limits::UNLIMITED
            },
        )
        .unwrap();
    w.job = metered;
    let (x, _y) = w.pair(nr::CHANNEL_CREATE);
    let writes = (0..64).find_map(|_| {
        match w.call(nr::CHANNEL_WRITE, [x, common::BASE, 32, common::BASE, 0, 0]) {
            Some(Err((s, _, _))) => Some(Some(s)),
            _ => None,
        }
    });
    w.job = job;
    let refused = |w: &mut common::World, n: usize, args: [u64; 6]| -> Option<Status> {
        match w.call(n, args) {
            Some(Err((s, _, _))) => Some(s),
            other => panic!("call {n} was meant to be refused: {other:?}"),
        }
    };
    for (n, status) in [
        (
            nr::VMO_CREATE,
            refused(&mut w, nr::VMO_CREATE, [4096, 0, 0, 0, 0, 0]),
        ),
        (
            nr::JOB_CREATE,
            refused(&mut w, nr::JOB_CREATE, [job_h, common::BASE, 64, 0, 0, 0]),
        ),
        (nr::CHANNEL_WRITE, writes.flatten()),
    ] {
        assert!(
            matches!(status, Some(Status::Quota | Status::NoMemory)),
            "call {n}: {status:?}"
        );
        let mut m = with_garbage(); // (the model's registry is not the world's: each refusal meets one with garbage in it)
        assert_eq!(asks(&mut m, n, status), yes, "a real refusal of call {n}");
    }
}

/// OQ2 (IF1): a socket's rights records are references the collector follows (`held`, `held_slice`) and lets go (`take_held`). A socket queued in itself (its reading end sent through
/// its own ring) and two ends that hold each other's far ends are garbage the pass frees; a socket queued in itself that a table also names is not freed, and the garbage count is
/// right after it.
#[test]
fn sockets_that_hold_themselves_or_each_other_are_garbage_and_one_a_table_names_is_kept() {
    use kcore::ipc::{socket_create_rights, socket_write_rights};
    let mut m = Model::new(100_000, 16);
    let mut t = m.us.shared.ktable.lock();
    let mut r = kcore::ipc::Kobjs::new(&m.us.shared.reg, &mut m.us.sec);
    // (a socket queued in itself)
    let (x, y) = socket_create_rights(&mut r, &mut t).unwrap();
    let oy = t.get(y).unwrap().obj;
    socket_write_rights(&mut r, &mut t, x, y, b"a").unwrap();
    // (two ends that hold each other's far ends)
    let (p, q) = socket_create_rights(&mut r, &mut t).unwrap();
    let (s0, s1) = socket_create_rights(&mut r, &mut t).unwrap();
    let (oq, os1) = (t.get(q).unwrap().obj, t.get(s1).unwrap().obj);
    socket_write_rights(&mut r, &mut t, p, s1, b"a").unwrap();
    socket_write_rights(&mut r, &mut t, s0, q, b"a").unwrap();
    // (one queued in itself that a table also names: the duplicate stays)
    let (u, v) = socket_create_rights(&mut r, &mut t).unwrap();
    let keep = t.duplicate(&mut r, v, abi::rights::Rights::SOCKET).unwrap();
    let kept = t.get(keep).unwrap().obj;
    socket_write_rights(&mut r, &mut t, u, v, b"a").unwrap();
    for h in [x, p, s0, u] {
        t.close(&mut r, h).unwrap();
    }
    drop(t);
    assert!(garbage(&m).len() >= 3, "the cycles are garbage");
    m.us.reg.want_pass();
    settle(&mut m);
    assert!(
        m.us.reg.is_alive(kept),
        "a socket a table names was freed (SW1)"
    );
    for o in [oy, oq, os1] {
        assert!(
            !m.us.reg.is_alive(o),
            "a socket that held itself or its peer's end was not freed"
        );
    }
    assert_eq!(garbage(&m).len(), 0, "garbage is left");
}
