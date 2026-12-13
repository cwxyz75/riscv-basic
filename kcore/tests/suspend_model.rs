//! EX1 and OLF4: the suspend count against a model of the machine around it, with the **strict** rule: SUSPENDED is up exactly while the thread is
//! parked at the return to user mode or stopped inside a blocking call. A thread is running user code, inside a call, asleep in a wait, stopped in a
//! wait's loop head (`suspend_blocks`) or parked; random `thread_suspend`, `thread_resume`, traps, calls that block, wakes, exceptions and kills. The
//! suspender does what `ksys::part_suspend` does under the target's `THREAD` (raise only for a parked thread, else count and wake) and the thread does
//! what `park_while_stopped` and `suspend_blocks` do. The negative control runs the old rule (raise for a thread found blocked), with a wake landing
//! between the look and the raise: the oracle must fail.
use kcore::suspend::{owed_entry, owed_remove, AtReturn, Resumed, Suspend, MAX_SUSPEND};
use std::sync::atomic::{AtomicBool, Ordering};

mod common;
use common::Rng;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Where {
    User,
    /// in a call that is running (at, or on its way to, a wait's loop head)
    InCall,
    /// asleep in a wait
    Waiting,
    /// stopped at a wait's loop head (`suspend_blocks`)
    Held,
    /// in the park at the return to user mode (its `UT.parked` is set)
    Parked,
}

/// What the model does when `thread_suspend` lands.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Rule {
    Strict,
    /// The negative control: look whether the thread is blocked, and raise for it (a wake may land in between).
    RaiseForBlocked,
}

struct Machine {
    s: Suspend,
    at: Where,
    signal: bool,
    /// The thread was killed: it ends, and the model starts a new one.
    killed: bool,
}

impl Machine {
    fn new() -> Machine {
        Machine {
            s: Suspend::new(),
            at: Where::User,
            signal: false,
            killed: false,
        }
    }

    fn raise(&mut self, ctx: &str) -> Result<(), String> {
        if self.signal {
            return Err(format!("{ctx}: raised twice"));
        }
        self.signal = true;
        Ok(())
    }

    fn suspend(&mut self, rule: Rule, rng: &mut Rng, ctx: &str) -> Result<(), String> {
        let looked_blocked = self.at == Where::Waiting;
        if rule == Rule::RaiseForBlocked && looked_blocked && rng.below(2) == 0 {
            // (the wake lands between the look and the raise: the thread runs in its call again)
            self.at = Where::InCall;
        }
        assert!(self.s.suspend());
        if self.at == Where::Parked {
            if let AtReturn::Park { raise: true } = self.s.return_to_user() {
                self.raise(ctx)?;
            }
            return Ok(());
        }
        if rule == Rule::RaiseForBlocked && looked_blocked {
            if self.s.blocks() {
                self.raise(ctx)?;
            }
            return Ok(());
        }
        // (the wake by id: a sleeper runs its wait's loop once more)
        if self.at == Where::Waiting {
            self.at = Where::InCall;
        }
        Ok(())
    }

    fn resumed(&mut self, r: Option<Resumed>, ctx: &str) -> Result<(), String> {
        if let Some(Resumed::Running { clear, wake }) = r {
            if clear {
                if !self.signal {
                    return Err(format!("{ctx}: cleared what was not up"));
                }
                self.signal = false;
            }
            if wake {
                match self.at {
                    // (the park's wake: it stays parked until it runs)
                    Where::Parked => {}
                    Where::Held => self.at = Where::InCall,
                    at => return Err(format!("{ctx}: a wake for a thread at {at:?}")),
                }
            } else if self.at == Where::Held {
                return Err(format!("{ctx}: a lost wake: the thread stays stopped"));
            }
        }
        Ok(())
    }

    /// The thread's own next step.
    fn run(&mut self, rng: &mut Rng, ctx: &str) -> Result<(), String> {
        match self.at {
            // a trap: a call, or an interrupt and the return
            Where::User => {
                if rng.below(2) == 0 {
                    self.at = Where::InCall;
                } else {
                    self.at_return(ctx)?;
                }
            }
            // the wait's loop head, or the call's end
            Where::InCall => {
                if rng.below(3) == 0 {
                    self.at_return(ctx)?;
                } else if self.s.may_block() {
                    if self.s.blocks() {
                        self.raise(ctx)?;
                    }
                    self.at = Where::Held;
                } else {
                    self.at = Where::Waiting;
                }
            }
            // its condition comes true
            Where::Waiting => self.at = Where::InCall,
            Where::Held => {}
            Where::Parked => {
                if !self.s.active() {
                    self.s.unparked();
                    self.at = Where::User;
                }
            }
        }
        Ok(())
    }

    fn at_return(&mut self, ctx: &str) -> Result<(), String> {
        match self.s.return_to_user() {
            AtReturn::Run => self.at = Where::User,
            AtReturn::Park { raise } => {
                if raise {
                    self.raise(ctx)?;
                }
                self.at = Where::Parked;
            }
        }
        Ok(())
    }

    fn check(&self, ctx: &str) -> Result<(), String> {
        let stopped_somewhere = matches!(self.at, Where::Held | Where::Parked);
        let want = stopped_somewhere && self.s.active();
        if self.signal != want {
            return Err(format!(
                "{ctx}: SUSPENDED is {} with the thread at {:?}, active {}",
                self.signal,
                self.at,
                self.s.active()
            ));
        }
        if self.s.stopped() != self.signal {
            return Err(format!("{ctx}: the state and the signal differ"));
        }
        if self.at == Where::Held && self.s.has_exception() {
            return Err(format!("{ctx}: a faulting thread is stopped in a call"));
        }
        if self.at == Where::Held && !self.s.active() {
            return Err(format!("{ctx}: a thread with count 0 is held: a lost wake"));
        }
        Ok(())
    }
}

fn run(seed: u64, rule: Rule) -> Result<(), String> {
    let mut rng = Rng::new(seed);
    let mut m = Machine::new();
    for step in 0..300 {
        let ctx = format!("seed {seed} step {step}");
        match rng.below(12) {
            0 | 1 => m.suspend(rule, &mut rng, &ctx)?,
            2 | 3 => {
                let r = m.s.resume();
                if r.is_none() && m.s.count() != 0 {
                    return Err(format!("{ctx}: a resume refused with a count"));
                }
                m.resumed(r, &ctx)?;
            }
            4 => {
                // an exception stops a thread that is running user code: it stops itself, then parks and raises
                if !m.s.has_exception() && m.at == Where::User {
                    m.s.stop_for_exception();
                    if rng.below(2) == 0 {
                        // (the delivery waits on its way to the park: it must not stop there)
                        m.at = Where::InCall;
                    } else {
                        m.at_return(&ctx)?;
                        if m.at != Where::Parked {
                            return Err(format!("{ctx}: an exception must park"));
                        }
                    }
                }
            }
            5 => {
                let r = m.s.release_exception();
                m.resumed(r, &ctx)?;
            }
            6 => {
                // killed where it is: it leaves without a resume
                if rng.below(16) == 0 {
                    // (held in its call it lowers SUSPENDED before it goes on, writing its reply)
                    if m.at == Where::Held {
                        if m.s.abandon_held() {
                            m.signal = false;
                        }
                        m.at = Where::InCall;
                        if m.signal || m.s.stopped() {
                            return Err(format!(
                                "{ctx}: a killed thread runs on with SUSPENDED up"
                            ));
                        }
                    }
                    m.killed = true;
                }
            }
            _ => m.run(&mut rng, &ctx)?,
        }
        if m.killed {
            m = Machine::new();
        }
        m.check(&ctx)?;
    }
    Ok(())
}

#[test]
fn suspended_is_up_exactly_while_the_thread_is_parked_or_stopped_in_its_call() {
    for seed in 1..=2000u64 {
        run(seed, Rule::Strict).unwrap();
    }
    // the limit
    let mut s = Suspend::new();
    for _ in 0..MAX_SUSPEND {
        assert!(s.suspend());
    }
    assert!(!s.suspend(), "the count has a limit");
    assert_eq!(s.count(), MAX_SUSPEND);
}

#[test]
fn raising_for_a_thread_found_blocked_is_caught() {
    let failed = (1..=300u64).any(|seed| run(seed, Rule::RaiseForBlocked).is_err());
    assert!(
        failed,
        "the oracle does not see a wake between the look and the raise"
    );
}

/// TTB3: the per-thread flag `stop_owed` (what the thread's own return and waits read with no lock, in place of the global count of suspended threads) equals
/// "the thread has a suspend state" (`suspend.is_some()`) after every step, whatever the sequence of suspends, resumes, exceptions, returns and ends: the flag
/// is made and cleared by `owed_entry` and `owed_remove` alone, in the same step as the slot it mirrors.
#[test]
fn the_stop_owed_flag_is_the_suspend_state_after_every_step() {
    for seed in 1..=300u64 {
        let mut rng = Rng::new(seed);
        let mut slot: Option<Suspend> = None;
        let owed = AtomicBool::new(false);
        for step in 0..300 {
            let ctx = format!("seed {seed} step {step}");
            match rng.below(8) {
                0 | 1 => {
                    // thread_suspend (the state is made if there is none)
                    let _ = owed_entry(&mut slot, &owed).suspend();
                }
                2 | 3 => {
                    // thread_resume: the state goes when the count falls to 0 and no exception holds it
                    if let Some(s) = slot.as_mut() {
                        if let Some(Resumed::Running { .. }) = s.resume() {
                            assert!(owed_remove(&mut slot, &owed).is_some(), "{ctx}");
                        }
                    }
                }
                4 => {
                    // a fault: the thread stops for its exception (state made if none)
                    owed_entry(&mut slot, &owed).stop_for_exception();
                }
                5 => {
                    // the exception is resolved with RETRY
                    if let Some(s) = slot.as_mut() {
                        if let Some(Resumed::Running { .. }) = s.release_exception() {
                            assert!(owed_remove(&mut slot, &owed).is_some(), "{ctx}");
                        }
                    }
                }
                6 => {
                    // the return to user mode, and a stop in a call
                    if let Some(s) = slot.as_mut() {
                        let _ = s.return_to_user();
                        let _ = s.blocks();
                    }
                }
                _ => {
                    // the thread ends (leave): the state goes with it, whatever it was
                    let _ = owed_remove(&mut slot, &owed);
                    assert!(slot.is_none(), "{ctx}");
                }
            }
            assert_eq!(
                owed.load(Ordering::Acquire),
                slot.is_some(),
                "{ctx}: stop_owed is suspend.is_some()"
            );
        }
    }
}
