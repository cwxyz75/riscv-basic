//! T188: the claim protocol of the FP and vector units (`kcore::fp::claim`, `drop_claim`, `light_target`, `quiet_return`) against a reference: the lock-free
//! paths of the kernel (a light save, a quiet return) only ever do what the locked path would have done as a no-op or into the same buffer, a thread always
//! sees its own registers, a kept token is never stale, and a claim never outlives the state it names.
//!
//! Mutations checked by hand (TESTING.md rule 9), reverted after each; all but the second make this test fail with the named invariant.
//! 1. (Gone with OLF2: `claim` no longer touches another hart's `FpHart`, which only that hart writes; the token decides nothing.)
//! 2. `light_target` without the `claim == tid` compare: **survives**. A thread's claim on its own hart cannot change between its return and its trap (only a
//!    load on that hart replaces it, and the hart runs this thread), so the compare is defence in depth for the lock-free reader, not something a walk reaches.
//! 3. `quiet_return` accepting `Initial`: I3 (the zero state is never loaded).
//! 4. `drop_claim` doing nothing (a thread that ended or was written keeps its cells): I1.
//! 5. `claim` without the `cells.claim(old) == tid` guard: I3 (it clears a claim that now belongs to another thread, which then reloads needlessly, and the
//!    count of zero-load scenarios fails).
//!
//! OSP4 part 3: the return goes by the claim alone (`FpHart::return_claimed`), and a thread whose frame says Clean on a hart whose claim names another may
//! load its saved copy with no lock (`claim_quiet`), which moves the claim without the holder or the hart's token (so I2, a kept token, is gone: the
//! token decides nothing now, and I1 no longer asks the holder). Mutations checked by hand, reverted after each:
//! 6. `claim_quiet` without clearing the other harts' claims: I1 (two claims) and I3 (the thread comes back to the old hart and skips a load).
//! 7. `claim` looking only at the holder (as before OSP4 part 3), with quiet claims in the walk: I1 and I3.
//! 8. `return_claimed` skipping the load when the hart's token matches (the old rule) with quiet claims in the walk: I3.
//! 9. `claim_quiet` without the load: I3.
//!
//! Since OSP4 part 3, mutation 3 **survives**: every
//! claim of a thread is cleared when its state is dropped or replaced (`drop_claim` looks at every hart), so no walk reaches a claim of an `Initial` frame
//! (the `Initial` arm stays as defence in depth). 4 and 6-9 fail as named; the loom/shuttle test `fp_claim_concurrency` covers the race of a lock-free
//! claim with a locked takeover.

use kcore::fp::{
    claim, claim_quiet, drop_claim, light_target, quiet_return, retire, ClaimCells, FpHart, FpRegs,
    FpThread, Fs, Held, Lazy, StateUnit, Tokens,
};
use std::cell::RefCell;

/// One thread's record behind its own lock (the kernel's `THREAD`): borrowed for a hold.
/// A thread record with its spare block made, as the kernel makes it with the thread (T388).
fn fresh() -> FpThread {
    FpThread::with_spare(kcore::fbox::FBox::try_new(FpRegs::ZERO).unwrap())
}

struct Record<'a>(RefCell<&'a mut FpThread>);
impl Held<FpRegs> for Record<'_> {
    fn hold<X>(&self, f: impl FnOnce(&mut FpThread) -> X) -> X {
        f(&mut self.0.borrow_mut())
    }
}

struct Rng(u64);
impl Rng {
    fn next(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x >> 12;
        x ^= x << 25;
        x ^= x >> 27;
        self.0 = x;
        x.wrapping_mul(0x2545_f491_4f6c_dd1d)
    }
    fn below(&mut self, n: u64) -> u64 {
        self.next() % n
    }
}

struct Cells(RefCell<Vec<(u64, usize)>>);
impl ClaimCells for Cells {
    fn claim(&self, h: usize) -> u64 {
        self.0.borrow()[h].0
    }
    fn buf(&self, h: usize) -> usize {
        self.0.borrow()[h].1
    }
    fn set(&self, h: usize, tid: u64, buf: usize) {
        self.0.borrow_mut()[h] = (tid, buf);
    }
    fn clear(&self, h: usize) {
        self.0.borrow_mut()[h] = (0, 0);
    }
    fn harts(&self) -> usize {
        self.0.borrow().len()
    }
    // (as the kernel's: a compare-and-swap of the claim, the address left)
    fn clear_if(&self, h: usize, tid: u64) -> bool {
        let mut c = self.0.borrow_mut();
        if c[h].0 == tid {
            c[h].0 = 0;
            true
        } else {
            false
        }
    }
}

struct Unit {
    regs: FpRegs,
    loads: u32,
}
impl StateUnit for Unit {
    type Regs = FpRegs;
    fn save(&mut self) -> FpRegs {
        self.regs.clone()
    }
    fn load(&mut self, r: &FpRegs) {
        self.loads += 1;
        self.regs = r.clone();
    }
}

fn garbage(rng: &mut Rng) -> FpRegs {
    let mut f = [0u64; 32];
    for x in f.iter_mut() {
        *x = rng.next();
    }
    FpRegs { f, fcsr: 0 }
}

/// Does this return try the lock-free load (half of them, so that the walk mixes the two)?
fn quiet_pick(rng: &mut Rng) -> bool {
    rng.below(2) == 0
}

fn run(seed: u64, nh: usize, nt: usize, steps: usize) {
    run_from(seed, nh, nt, steps, 0);
}

/// `run` with the token counter started at `first` (CNT1: past its end every state gets `NO_TOKEN`, which no hart holds).
fn run_from(seed: u64, nh: usize, nt: usize, steps: usize, first: u64) {
    let mut rng = Rng(seed);
    let cells = Cells(RefCell::new(vec![(0, 0); nh]));
    let tokens = Tokens::starting_at(first);
    let mut units: Vec<Unit> = (0..nh)
        .map(|_| Unit {
            regs: garbage(&mut rng),
            loads: 0,
        })
        .collect();
    let mut harts: Vec<FpHart> = (0..nh).map(|_| FpHart::new()).collect();
    let mut ts: Vec<FpThread> = (0..nt).map(|_| fresh()).collect();
    let mut alive = vec![true; nt];
    let mut want: Vec<Option<FpRegs>> = vec![None; nt];
    let mut frame = vec![Lazy::Off; nt];
    // the thread running on each hart (none: the hart runs something that has no unit state)
    let mut cur: Vec<Option<usize>> = vec![None; nh];
    let tid = |t: usize| t as u64 + 1;
    let on_some_hart = |cur: &Vec<Option<usize>>, t: usize| cur.contains(&Some(t));

    for step in 0..steps {
        let h = rng.below(nh as u64) as usize;
        match rng.below(10) {
            // schedule a thread onto this hart (a migration when it last ran elsewhere): the old one has trapped before, so its frame is not Dirty
            0 | 1 => {
                let t = rng.below(nt as u64) as usize;
                if alive[t] && !on_some_hart(&cur, t) {
                    if let Some(old) = cur[h] {
                        // (it leaves through a trap, which saved what it dirtied)
                        trap(
                            &cells,
                            &mut harts,
                            &mut ts,
                            &mut units,
                            &mut frame,
                            &tokens,
                            h,
                            old,
                            tid(old),
                            rng.below(2) == 0,
                        );
                        assert_ne!(frame[old], Lazy::Dirty);
                    }
                    cur[h] = Some(t);
                    // the return to user mode
                    ret(
                        &cells,
                        &mut harts,
                        &mut ts,
                        &mut units,
                        &want,
                        &mut frame,
                        &tokens,
                        h,
                        t,
                        tid(t),
                        quiet_pick(&mut rng),
                    );
                }
            }
            // a trap and the return: a light save when the claim allows it, the locked save otherwise
            2..=5 => {
                if let Some(t) = cur[h] {
                    trap(
                        &cells,
                        &mut harts,
                        &mut ts,
                        &mut units,
                        &mut frame,
                        &tokens,
                        h,
                        t,
                        tid(t),
                        rng.below(2) == 0,
                    );
                    ret(
                        &cells,
                        &mut harts,
                        &mut ts,
                        &mut units,
                        &want,
                        &mut frame,
                        &tokens,
                        h,
                        t,
                        tid(t),
                        quiet_pick(&mut rng),
                    );
                }
            }
            // user code: first use enables the unit; or it writes registers
            6 | 7 => {
                if let Some(t) = cur[h] {
                    if want[t].is_none() {
                        assert!(ts[t].enable_spare(&tokens));
                        want[t] = Some(FpRegs::ZERO);
                        frame[t] = Lazy::Initial;
                        ret(
                            &cells,
                            &mut harts,
                            &mut ts,
                            &mut units,
                            &want,
                            &mut frame,
                            &tokens,
                            h,
                            t,
                            tid(t),
                            quiet_pick(&mut rng),
                        );
                    } else {
                        let i = rng.below(32) as usize;
                        let v = rng.next();
                        units[h].regs.f[i] = v;
                        want[t].as_mut().unwrap().f[i] = v;
                        frame[t] = Lazy::Dirty;
                    }
                }
            }
            // a debugger writes a parked thread's registers
            8 => {
                let t = rng.below(nt as u64) as usize;
                if alive[t] && want[t].is_some() && !on_some_hart(&cur, t) {
                    drop_claim(&cells, tid(t));
                    let r = garbage(&mut rng);
                    assert!(ts[t].write_regs(&tokens, |regs| *regs = r.clone()));
                    want[t] = Some(r);
                    frame[t] = Lazy::Initial;
                }
            }
            // a thread ends
            _ => {
                let t = rng.below(nt as u64) as usize;
                if alive[t] && !on_some_hart(&cur, t) && rng.below(4) == 0 {
                    retire(&cells, &Record(RefCell::new(&mut ts[t])), tid(t));
                    assert!(!ts[t].enabled(), "a retired thread keeps no state");
                    alive[t] = false;
                    want[t] = None;
                    frame[t] = Lazy::Off;
                }
            }
        }
        // the invariants, for every hart and thread
        #[allow(clippy::needless_range_loop)] // (the hart index is what the cells take)
        for hh in 0..nh {
            let c = cells.claim(hh);
            if c != 0 {
                let t = (c - 1) as usize;
                // I1: one claim per thread, naming its box
                assert!(
                    alive[t] && ts[t].enabled(),
                    "seed {seed} step {step}: I1 claim {c} names no state"
                );
                assert_eq!(
                    cells.buf(hh),
                    ts[t].regs_ptr().unwrap() as usize,
                    "seed {seed} step {step}: I1 buffer is not the thread's box"
                );
                for h2 in 0..nh {
                    assert!(
                        h2 == hh || cells.claim(h2) != c,
                        "seed {seed} step {step}: I1 two claims"
                    );
                }
                // I5: a claim of a thread that is not running names its latest state (it is what a return there keeps)
                if !on_some_hart(&cur, t) {
                    assert_eq!(
                        &units[hh].regs,
                        want[t].as_ref().unwrap(),
                        "seed {seed} step {step}: I5 hart {hh} claims thread {t} without its registers"
                    );
                }
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn ret(
    cells: &Cells,
    harts: &mut [FpHart],
    ts: &mut [FpThread],
    units: &mut [Unit],
    want: &[Option<FpRegs>],
    frame: &mut [Lazy],
    _tokens: &Tokens,
    h: usize,
    t: usize,
    tid: u64,
    quiet: bool,
) {
    if want[t].is_none() {
        assert!(quiet_return(cells, h, tid, Lazy::Off));
        return;
    }
    if !quiet_return(cells, h, tid, frame[t]) {
        if frame[t] == Lazy::Clean && quiet {
            // (OSP4 part 3: the saved copy loaded with no lock, the claim moved)
            let p = ts[t].regs_ptr().unwrap();
            // SAFETY: `p` is `ts[t]`'s box, alive and not aliased in this single-threaded model (the kernel reads it through the published address).
            claim_quiet(cells, &mut units[h], unsafe { &*p }, tid, h);
        } else {
            let here = cells.claim(h) == tid;
            let fs = harts[h].return_claimed(&ts[t], &mut units[h], here);
            assert_eq!(fs, Fs::Clean);
            claim(cells, &mut ts[t], &harts[h], tid, h);
            if frame[t] == Lazy::Initial {
                frame[t] = Lazy::Clean;
            }
        }
    }
    // I3: whichever path, the unit holds the thread's registers when it returns
    assert_eq!(
        &units[h].regs,
        want[t].as_ref().unwrap(),
        "I3: thread {t} on hart {h} does not see its own registers (frame {:?})",
        frame[t]
    );
}

#[allow(clippy::too_many_arguments)]
fn trap(
    cells: &Cells,
    harts: &mut [FpHart],
    ts: &mut [FpThread],
    units: &mut [Unit],
    frame: &mut [Lazy],
    tokens: &Tokens,
    h: usize,
    t: usize,
    tid: u64,
    light: bool,
) {
    if frame[t] != Lazy::Dirty {
        return;
    }
    if light {
        if let Some(buf) = light_target(cells, h, tid) {
            // I4: the address is this thread's box
            assert_eq!(
                buf,
                ts[t].regs_ptr().unwrap() as usize,
                "I4: a light save into another thread's box"
            );
            let regs = units[h].regs.clone();
            // SAFETY: the address is `ts[t]`'s box, alive and not aliased in this single-threaded model.
            unsafe { *(buf as *mut FpRegs) = regs };
            frame[t] = Lazy::Clean;
            return;
        }
    }
    assert!(harts[h].trap_entry(&mut ts[t], true, tokens, &mut units[h]));
    claim(cells, &mut ts[t], &harts[h], tid, h);
    frame[t] = Lazy::Clean;
}

#[test]
fn claims_keep_every_thread_on_its_own_registers_and_no_token_stale() {
    for seed in 1..=300u64 {
        run(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1, 1, 3, 400);
        run(seed.wrapping_mul(0xC2B2_AE3D_27D4_EB4F) | 1, 2, 4, 500);
        run(seed.wrapping_mul(0x1656_67B1_9E37_79F9) | 1, 4, 6, 600);
    }
}

/// CNT1 (T261): the claim protocol across the end of the token counter: a run from three tokens before the end, so nearly every state has
/// `NO_TOKEN`; the claims still keep every thread on its own registers (I3, I4).
#[test]
fn claims_hold_across_the_end_of_the_token_counter() {
    for seed in 1..=200u64 {
        run_from(
            seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1,
            2,
            4,
            500,
            u64::MAX - 3,
        );
        run_from(
            seed.wrapping_mul(0x1656_67B1_9E37_79F9) | 1,
            4,
            6,
            600,
            u64::MAX - 3,
        );
    }
}

#[test]
fn a_thread_alone_on_its_hart_loads_once_and_returns_without_the_lock() {
    let cells = Cells(RefCell::new(vec![(0, 0)]));
    let tokens = Tokens::new();
    let mut unit = Unit {
        regs: FpRegs::ZERO,
        loads: 0,
    };
    let mut harts = [FpHart::new()];
    let mut t = fresh();
    t.enable_spare(&tokens);
    // first return: Initial, the lock is owed, one load
    assert!(!quiet_return(&cells, 0, 1, Lazy::Initial));
    assert_eq!(harts[0].return_to_user(&t, &mut unit), Fs::Clean);
    claim(&cells, &mut t, &harts[0], 1, 0);
    // later returns: quiet, no load
    for frame in [Lazy::Clean, Lazy::Dirty] {
        assert!(quiet_return(&cells, 0, 1, frame));
    }
    assert_eq!(unit.loads, 1);
}

#[test]
fn another_threads_claim_is_not_cleared_by_a_stale_holder() {
    let cells = Cells(RefCell::new(vec![(0, 0); 2]));
    let tokens = Tokens::new();
    let mut u = [
        Unit {
            regs: FpRegs::ZERO,
            loads: 0,
        },
        Unit {
            regs: FpRegs::ZERO,
            loads: 0,
        },
    ];
    let mut harts = [FpHart::new(), FpHart::new()];
    let (mut a, mut b) = (fresh(), fresh());
    a.enable_spare(&tokens);
    b.enable_spare(&tokens);
    // A claims hart 0, then B takes hart 0 over (A's holder is stale), then A runs on hart 1
    harts[0].return_to_user(&a, &mut u[0]);
    claim(&cells, &mut a, &harts[0], 1, 0);
    harts[0].return_to_user(&b, &mut u[0]);
    claim(&cells, &mut b, &harts[0], 2, 0);
    harts[1].return_to_user(&a, &mut u[1]);
    claim(&cells, &mut a, &harts[1], 1, 1);
    assert_eq!(cells.claim(0), 2, "B keeps hart 0");
    assert_eq!(cells.claim(1), 1);
    drop_claim(&cells, 1);
    assert_eq!(cells.claim(1), 0);
    assert_eq!(cells.claim(0), 2);
}

/// OSP4 part 3 (the suite's `pairs_on_different_harts_share_no_lock`): two threads taking turns on one hart, each dirtying its registers between its
/// trap and the switch (a `channel_call` pair on RVA23U64, whose compiled code touches the vector unit), return with no lock after the first round: each
/// return loads the thread's saved copy (`claim_quiet`) and the claim follows it, and each sees its own registers.
#[test]
fn two_threads_taking_turns_on_one_hart_load_with_no_lock() {
    let cells = Cells(RefCell::new(vec![(0, 0)]));
    let tokens = Tokens::new();
    let mut unit = Unit {
        regs: FpRegs::ZERO,
        loads: 0,
    };
    let mut harts = [FpHart::new()];
    let mut ts = [fresh(), fresh()];
    let mut want = [FpRegs::ZERO, FpRegs::ZERO];
    let mut locked = 0u32;
    for t in &mut ts {
        assert!(t.enable_spare(&tokens));
    }
    for round in 0..50u64 {
        for i in 0..2usize {
            let tid = i as u64 + 1;
            // the return to user mode
            if !quiet_return(&cells, 0, tid, Lazy::Clean) {
                if round == 0 {
                    // (the first: Initial, the locked way)
                    locked += 1;
                    harts[0].return_claimed(&ts[i], &mut unit, cells.claim(0) == tid);
                    claim(&cells, &mut ts[i], &harts[0], tid, 0);
                } else {
                    let p = ts[i].regs_ptr().unwrap();
                    // SAFETY: `ts[i]`'s box, alive, not aliased here.
                    claim_quiet(&cells, &mut unit, unsafe { &*p }, tid, 0);
                }
            }
            assert_eq!(
                unit.regs, want[i],
                "thread {i} sees its own registers in round {round}"
            );
            assert_eq!(cells.claim(0), tid);
            // user code dirties a register, then the trap saves it (lightly: the claim names the thread)
            unit.regs.f[i] = round * 2 + i as u64 + 1;
            want[i].f[i] = round * 2 + i as u64 + 1;
            let buf = light_target(&cells, 0, tid).expect("the claim names the running thread");
            // SAFETY: the thread's own box, as above.
            unsafe { *(buf as *mut FpRegs) = unit.regs.clone() };
        }
    }
    assert_eq!(
        locked, 2,
        "only the first return of each thread takes the lock"
    );
    assert_eq!(unit.loads, 100, "every return after a switch loads");
}
