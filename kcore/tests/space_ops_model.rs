//! NR5 (OD419): the calls in flight on an address space's ranges. Several actors (an unmap, a REPLACE, a protect each) run one step at a time over one space,
//! interleaved at random, with kills at random points. A call refused for a range another call holds (`Held`, the token from `refused_by`) joins the sleepers of that call's operation
//! (`kcore::fence`'s rules over a `Vec` model of the list: the kernel's is `klock`'s intrusive list, `ksys/tests/spaceop_lend.rs` runs the lend over it) and is
//! made again only when that operation ends.
//!
//! After every step: a sleeper is linked on an operation that is live and on no other, and every linked record's actor is asleep on it; a region marked by a **live**
//! token belongs to a call that is running (an unmap's dying marks, a REPLACE's replacing marks), and a region marked by a token with no live operation is a dying
//! orphan of a **killed** unmapper (or `OP_ORPHAN`). At the end every actor has finished (a sleeper that is never woken is the failure), no operation is left, a
//! REPLACE over the whole window adopts the orphans (an abort gives them back as orphans; the swap takes them), and an unmap over them clears them.
//!
//! Mutation checks (each must be caught by the model): an end that forgets to detach its sleepers, and a killed unmapper that does not end its operation.
mod common;
use common::{FakeMem, Rng};
use kcore::aspace::{
    AddressSpace, Gone, OpKind, ProtectError, RegionError, VmoRef, Vmos, OP_ORPHAN,
};
use kcore::fence::{self, Sleepers, VecSleepers, BATCH};
use kcore::frame::FrameDb;
use kcore::job::Jobs;
use kcore::pagetable::{PageTable, Perms};
use kcore::vmofam::Single;
use kcore::Mm;
use std::collections::{BTreeSet, HashMap};

const PAGE: u64 = 4096;
const WIN: u64 = 32;
const BASE: u64 = 0xffff_ffd0_0000_0000;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Mutation {
    None,
    /// The end does not take its sleepers off the list.
    EndForgetsSleepers,
    /// A killed unmapper leaves its operation in place (no end, no wake).
    KilledKeepsOp,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Call {
    Unmap,
    Replace,
    Protect,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Phase {
    Idle,
    Running(u32),
    /// Asleep on this token, as record `rec` of its list.
    Asleep(u32, usize),
    Done,
}

struct Actor {
    call: Call,
    range: (u64, u64),
    phase: Phase,
    cursor: u64,
    calls_left: u32,
}

struct World {
    mm: Mm<FakeMem>,
    vmos: Vmos,
    jobs: Jobs,
    a: AddressSpace,
    vid: u64,
    actors: Vec<Actor>,
    /// Each live operation's sleepers (the record of a sleeper is made when it joins; the actor knows its index).
    lists: HashMap<u32, VecSleepers>,
    /// The tokens of unmappers that were killed: their dying marks are orphans.
    killed: BTreeSet<u32>,
    mutation: Mutation,
    refusals: u32,
    wakes: u32,
}

fn rw() -> Perms {
    Perms {
        read: true,
        write: true,
        exec: false,
        user: false,
    }
}

fn world(seed: u64, mutation: Mutation, rng: &mut Rng) -> World {
    let mut mm = Mm {
        db: FrameDb::new(2000, 500),
        mem: FakeMem::default(),
    };
    let mut vmos = Vmos::new();
    let mut jobs = Jobs::new();
    let mut a = AddressSpace::new(PageTable::new(&mut mm).unwrap());
    let vid = vmos.create(&mut jobs, 64).id;
    // (regions of four pages each over the window, with holes)
    for i in 0..WIN / 4 {
        if rng.chance(80) {
            let v = vmos.vr(vid);
            a.map_region(&mut vmos, BASE + i * 4 * PAGE, 4, v, i * 4, rw())
                .unwrap();
        }
    }
    let n = 3 + rng.below(3) as usize;
    let actors = (0..n)
        .map(|_| Actor {
            call: Call::Unmap,
            range: (0, 1),
            phase: Phase::Done,
            cursor: 0,
            calls_left: 6,
        })
        .collect();
    let _ = seed;
    World {
        mm,
        vmos,
        jobs,
        a,
        vid,
        actors,
        lists: HashMap::new(),
        killed: BTreeSet::new(),
        mutation,
        refusals: 0,
        wakes: 0,
    }
}

fn tid_of(i: usize) -> u64 {
    100 + i as u64
}

impl World {
    /// Arm actor `i` with its next call, or leave it done.
    fn arm(&mut self, i: usize, rng: &mut Rng) {
        let act = &mut self.actors[i];
        if act.calls_left == 0 {
            act.phase = Phase::Done;
            return;
        }
        act.calls_left -= 1;
        act.call = match rng.below(5) {
            0 | 1 => Call::Unmap,
            2 | 3 => Call::Replace,
            _ => Call::Protect,
        };
        let s = rng.below(WIN);
        let n = 1 + rng.below((WIN - s).min(10));
        act.range = (s, n);
        act.phase = Phase::Idle;
    }

    /// A refused call of actor `i` joins the sleepers of operation `t`, or is made again at once when `t` has ended.
    fn sleep_on(&mut self, i: usize, t: u32) {
        let holder = self.a.op_holder(t);
        let list = self.lists.entry(t).or_default();
        let rec = list.make(tid_of(i), VmoRef::NONE);
        match fence::join(list, rec, holder, (0, 0)) {
            fence::Join::Joined(_) => {
                self.actors[i].phase = Phase::Asleep(t, rec);
                self.refusals += 1;
            }
            // (the operation ended: nothing linked, the call is made again)
            _ => self.actors[i].phase = Phase::Idle,
        }
    }

    /// The end of operation `token`: marked ended, its sleepers taken off 16 at a time and woken (they make their calls again), the record dropped.
    fn end_op(&mut self, token: u32) -> Result<(), String> {
        self.a.op_end(token);
        if self.mutation != Mutation::EndForgetsSleepers {
            if let Some(list) = self.lists.get_mut(&token) {
                loop {
                    let mut out = [0u64; BATCH];
                    let n = fence::collect(list, &[VmoRef::NONE], &mut out);
                    for &t in &out[..n] {
                        let i = (t - 100) as usize;
                        self.actors[i].phase = Phase::Idle;
                        self.wakes += 1;
                    }
                    if n < BATCH {
                        break;
                    }
                }
                if !list.list.is_empty() {
                    return Err(format!("operation {token} ended with sleepers on its list"));
                }
            }
            self.lists.remove(&token);
        }
        self.a.op_release(&mut self.jobs, token);
        Ok(())
    }

    fn step(&mut self, i: usize, rng: &mut Rng) -> Result<(), String> {
        let (s, n) = self.actors[i].range;
        let (start, len) = (BASE + s * PAGE, n * PAGE);
        match (self.actors[i].call, self.actors[i].phase) {
            (_, Phase::Done | Phase::Asleep(..)) => {}
            (Call::Protect, Phase::Idle) => {
                let mut mem = Single::new(&mut self.mm, &mut self.vmos, &mut self.jobs);
                match self.a.protect_begin_in(&mut mem, start, len, Perms::R) {
                    Err(ProtectError::Held) => {
                        let t = self.a.refused_by();
                        self.sleep_on(i, t)
                    }
                    // (anything else: done; a range with a hole is NotMapped)
                    _ => self.arm(i, rng),
                }
            }
            (Call::Unmap, Phase::Idle) => {
                let tok = self
                    .a
                    .op_begin(&mut self.jobs, OpKind::Unmap, tid_of(i))
                    .unwrap();
                let mut mem = Single::new(&mut self.mm, &mut self.vmos, &mut self.jobs);
                match self.a.unmap_begin_op_in(&mut mem, start, len, tok) {
                    Ok(_) => {
                        self.actors[i].phase = Phase::Running(tok);
                    }
                    Err(RegionError::Held) => {
                        let t = self.a.refused_by();
                        self.a.op_cancel(&mut self.jobs, tok);
                        self.sleep_on(i, t);
                    }
                    Err(e) => return Err(format!("unmap begin: {e:?}")),
                }
            }
            (Call::Replace, Phase::Idle) => {
                let tok = self
                    .a
                    .op_begin(&mut self.jobs, OpKind::Replace, tid_of(i))
                    .unwrap();
                let (s0, e0) = (start, start + len);
                let had_dying = self
                    .a
                    .region_marks()
                    .iter()
                    .any(|m| m.3 && m.0 < e0 && m.0 + m.1 * 4096 > s0);
                let mut mem = Single::new(&mut self.mm, &mut self.vmos, &mut self.jobs);
                let begun = self.a.replace_begin_op_in(&mut mem, start, len, tok);
                // (a REPLACE takes over a dying region as an orphan only when no unmap is still stepping: that unmap would finish with its region gone from under it)
                if begun.is_ok() && had_dying && self.actors.iter().any(|a| {
                    a.call == Call::Unmap
                        && matches!(a.phase, Phase::Running(t) if self.a.live_token(t).is_some())
                }) {
                    return Err(
                        "a REPLACE adopted a dying region while an unmap was still stepping".into(),
                    );
                }
                match begun {
                    Ok(()) => {
                        self.actors[i].phase = Phase::Running(tok);
                        self.actors[i].cursor = start;
                    }
                    Err(RegionError::Held) => {
                        let t = self.a.refused_by();
                        self.a.op_cancel(&mut self.jobs, tok);
                        self.sleep_on(i, t);
                    }
                    Err(e) => return Err(format!("replace begin: {e:?}")),
                }
            }
            (Call::Unmap, Phase::Running(tok)) => {
                if rng.chance(8) {
                    // killed: the steps stop, and the operation ends first on the way out; the regions not cleared stay marked, orphans
                    self.killed.insert(tok);
                    if self.mutation != Mutation::KilledKeepsOp {
                        self.end_op(tok)?;
                    }
                    self.arm(i, rng);
                    return Ok(());
                }
                let mut mem = Single::new(&mut self.mm, &mut self.vmos, &mut self.jobs);
                let mut gone = Gone::new();
                let (done, _) =
                    self.a
                        .unmap_step_in(&mut mem, start, start + len, 1, u64::MAX, &mut gone);
                gone.release(&mut mem);
                if done {
                    // (the steps took every dying region of the range, whoever marked it; and none was taken over meanwhile by a REPLACE that adopted it as an orphan
                    // while this unmap was still stepping: it waits for a live unmap instead)
                    let (s0, e0) = (start, start + len);
                    if let Some(m) = self.a.region_marks().iter().find(|m| {
                        m.3 && m.0 < e0 && m.0 + m.1 * 4096 > s0 && self.a.live_token(m.2).is_none()
                    }) {
                        return Err(format!(
                            "an unmap reported done with an orphan left in its range (a dying region of a live unmap's is its own to clear): {m:?}, range {s0}..{e0}, marks {:?}",
                            self.a.region_marks()
                        ));
                    }
                    self.end_op(tok)?;
                    self.arm(i, rng);
                }
            }
            (Call::Replace, Phase::Running(tok)) => {
                let end = start + len;
                let mut cursor = self.actors[i].cursor;
                self.a
                    .replace_clear_step(&mut self.mm, &mut cursor, end, 2, 64);
                self.actors[i].cursor = cursor;
                if cursor >= end {
                    let mut mem = Single::new(&mut self.mm, &mut self.vmos, &mut self.jobs);
                    let v = kcore::vmofam::MemAccess::family_of(
                        &mut mem,
                        VmoRef {
                            id: self.vid,
                            uid: 0,
                        },
                    )
                    .vmos
                    .vr(self.vid);
                    // (a replacement over a hole reserves nothing: another call may make a region in it before the swap, which the swap's checks refuse as `Busy`: the call
                    // gives up and its caller makes it again, until NR6 reserves the hole; every other refusal is a failure of the model)
                    let swapped = if rng.chance(30) {
                        None
                    } else {
                        match self
                            .a
                            .replace_prepare_in(&mut mem, (start, len, tok), (v, 0), rw())
                        {
                            Ok(fam) => Some(fam),
                            Err(RegionError::Busy) => None,
                            Err(e) => return Err(format!("replace prepare: {e:?}")),
                        }
                    };
                    match swapped {
                        Some(fam) => self.a.replace_swap_in(
                            &mut mem,
                            (start, end),
                            (v, 0, 0, fam),
                            (rw(), rw()),
                        ),
                        None => self.a.replace_abort_in(&mut mem, (start, end), tok),
                    }
                    self.end_op(tok)?;
                    self.arm(i, rng);
                }
            }
            (Call::Protect, Phase::Running(_)) => unreachable!("a protect holds no operation"),
        }
        Ok(())
    }

    /// The invariants, after every step.
    fn check(&self) -> Result<(), String> {
        // the lists: a linked record is on a live operation, and its actor is asleep on it
        for (&t, list) in &self.lists {
            for &rec in &list.list {
                if self.a.op_holder(t).is_none() {
                    return Err(format!(
                        "a sleeper is linked on operation {t}, which has ended"
                    ));
                }
                let (tid, _) = list.sleeper(rec);
                let i = (tid - 100) as usize;
                if self.actors[i].phase != Phase::Asleep(t, rec) {
                    return Err(format!(
                        "record {rec} of operation {t} is linked, its actor is {:?}",
                        self.actors[i].phase
                    ));
                }
            }
        }
        for (i, act) in self.actors.iter().enumerate() {
            if let Phase::Asleep(t, rec) = act.phase {
                if !self.lists.get(&t).is_some_and(|l| l.linked(rec)) {
                    return Err(format!(
                        "actor {i} is asleep on operation {t} and not on its list: a lost wake"
                    ));
                }
            }
        }
        // the marks: a live token's regions belong to a running call; a dead token's are dying orphans of a killed unmapper
        for (start, _pages, held, dying) in self.a.region_marks() {
            if self.a.live_token(held).is_some() {
                let owner = self
                    .actors
                    .iter()
                    .position(|x| x.phase == Phase::Running(held));
                let Some(o) = owner else {
                    return Err(format!("region {start:#x} is marked by live token {held}, which no running call holds"));
                };
                let want_dying = self.actors[o].call == Call::Unmap;
                if dying != want_dying {
                    return Err(format!(
                        "region {start:#x}: the mark's kind is not its call's"
                    ));
                }
            } else if !(dying && (held == OP_ORPHAN || self.killed.contains(&held))) {
                return Err(format!(
                    "region {start:#x} is marked by token {held}, which no live operation holds and no killed unmapper left (dying {dying})"
                ));
            }
        }
        Ok(())
    }
}

/// One run: `Ok` when every invariant held and every actor finished.
fn run(seed: u64, mutation: Mutation) -> Result<(u32, u32), String> {
    let mut rng = Rng::new(seed);
    let mut w = world(seed, mutation, &mut rng);
    for i in 0..w.actors.len() {
        w.arm(i, &mut rng);
    }
    let mut turns = 0u32;
    while w.actors.iter().any(|x| x.phase != Phase::Done) {
        turns += 1;
        if turns > 20_000 {
            let stuck: Vec<_> = w.actors.iter().map(|x| (x.call, x.phase)).collect();
            return Err(format!(
                "seed {seed}: no progress after {turns} turns, a sleeper is never woken: {stuck:?}"
            ));
        }
        let i = rng.below(w.actors.len() as u64) as usize;
        w.step(i, &mut rng)
            .map_err(|e| format!("seed {seed} turn {turns}: {e}"))?;
        w.check()
            .map_err(|e| format!("seed {seed} turn {turns}: {e}"))?;
    }
    if mutation == Mutation::None {
        if w.a.ops_in_flight() != 0 {
            return Err(format!(
                "seed {seed}: {} operations left",
                w.a.ops_in_flight()
            ));
        }
        // the orphans of killed unmappers: a REPLACE over the window adopts them (an abort gives them back as orphans), an unmap clears them
        let orphans: Vec<_> = w.a.region_marks();
        let mut mem = Single::new(&mut w.mm, &mut w.vmos, &mut w.jobs);
        let tok =
            w.a.replace_begin_in(&mut mem, BASE, WIN * PAGE)
                .map_err(|e| {
                    format!("seed {seed}: a REPLACE met only orphans and was refused: {e:?}")
                })?;
        if !w.a.region_marks().iter().all(|m| m.2 == tok && !m.3) {
            return Err(format!(
                "seed {seed}: the REPLACE did not adopt every orphan: {:?}",
                w.a.region_marks()
            ));
        }
        w.a.replace_abort_in(&mut mem, (BASE, BASE + WIN * PAGE), tok);
        w.a.op_end(tok);
        w.a.op_release(&mut w.jobs, tok);
        // (the same regions, dying again, held by no live operation: their tokens are `OP_ORPHAN` now)
        let shape =
            |m: &[(u64, u64, u32, bool)]| m.iter().map(|x| (x.0, x.1, x.3)).collect::<Vec<_>>();
        if shape(&w.a.region_marks()) != shape(&orphans)
            || w.a.region_marks().iter().any(|m| m.2 != OP_ORPHAN)
        {
            return Err(format!(
                "seed {seed}: an abort did not give the adopted orphans back as they were"
            ));
        }
        let mut mem = Single::new(&mut w.mm, &mut w.vmos, &mut w.jobs);
        w.a.unmap_begin_in(&mut mem, BASE, WIN * PAGE)
            .map_err(|e| format!("seed {seed}: {e:?}"))?;
        let mut gone = Gone::new();
        while !w
            .a
            .unmap_step_in(&mut mem, BASE, BASE + WIN * PAGE, 64, u64::MAX, &mut gone)
            .0
        {}
        gone.release(&mut mem);
        if !w.a.region_marks().is_empty() || w.a.region_count() != 0 {
            return Err(format!("seed {seed}: an unmap left regions or marks"));
        }
    }
    Ok((w.refusals, w.wakes))
}

#[test]
fn held_off_calls_wait_for_exactly_the_call_that_holds_them() {
    let (mut refusals, mut wakes) = (0, 0);
    for seed in 1..=200u64 {
        let (r, k) = run(seed, Mutation::None).unwrap_or_else(|e| panic!("{e}"));
        refusals += r;
        wakes += k;
    }
    // (the positive control: the runs did make calls wait, and each was woken by its holder's end)
    assert!(
        refusals > 100,
        "only {refusals} calls were held off in 200 runs"
    );
    assert!(
        wakes > 0 && wakes <= refusals,
        "{wakes} wakes for {refusals} refusals"
    );
}

#[test]
fn an_end_that_forgets_its_sleepers_is_caught() {
    let caught = (1..=200u64).any(|seed| run(seed, Mutation::EndForgetsSleepers).is_err());
    assert!(
        caught,
        "no run noticed a sleeper left on an ended operation"
    );
}

#[test]
fn a_killed_unmapper_that_does_not_end_its_operation_is_caught() {
    let caught = (1..=200u64).any(|seed| run(seed, Mutation::KilledKeepsOp).is_err());
    assert!(
        caught,
        "no run noticed a sleeper never woken or a mark of an operation nobody runs"
    );
}
