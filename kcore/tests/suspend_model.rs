//! EX1, OLF4 and SGN1: the two suspend counts against a model of the machine around them, with the **strict** rule: SUSPENDED is up exactly while the
//! thread is parked at the return to user mode or stopped inside a blocking call, and STOPPED_AT_USER only while it is parked at the return. A thread is
//! running user code, inside a call, asleep in a wait, stopped in a wait's loop head (`suspend_blocks`) or parked; random `thread_suspend` and
//! `thread_resume` of either count, traps, calls that block, wakes (a condition's or an interrupt's), exceptions and kills. The suspender does what
//! `ksys::part_suspend` does under the target's `THREAD` (raise only for a parked thread, else count, wake for the anywhere count only) and the thread
//! does what `park_while_stopped` and `suspend_blocks` do. Never parked or held while nothing holds the thread; never in user code while a count is above
//! 0. Negative controls: the old rule (raise for a thread found blocked, with a wake landing between the look and the raise), and a resume of the
//! anywhere count that leaves a thread held in its call because the at_user count is above 0: the oracle must fail for each.
use kcore::suspend::{owed_entry, owed_remove, AtReturn, Resumed, Suspend, Words, MAX_SUSPEND};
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

/// What the model does wrong, if anything.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Rule {
    Strict,
    /// Negative control: look whether the thread is blocked, and raise for it (a wake may land in between).
    RaiseForBlocked,
    /// Negative control: the old resume, which releases nothing while any count is above 0.
    HeldUntilBothZero,
}

struct Machine {
    s: Suspend,
    at: Where,
    /// The thread object's words.
    sig: Words,
    /// The thread was killed: it ends, and the model starts a new one.
    killed: bool,
}

impl Machine {
    fn new() -> Machine {
        Machine {
            s: Suspend::new(),
            at: Where::User,
            sig: Words::default(),
            killed: false,
        }
    }

    fn counted(&self) -> bool {
        self.s.count(false) > 0 || self.s.count(true) > 0
    }

    /// The words are stored because the code says a signal rose: at least one of them must be new.
    fn raise(&mut self, ctx: &str) -> Result<(), String> {
        let w = self.s.words();
        if !((w.suspended && !self.sig.suspended) || (w.at_user && !self.sig.at_user)) {
            return Err(format!("{ctx}: raised twice"));
        }
        self.sig = w;
        Ok(())
    }

    fn suspend(
        &mut self,
        at_user: bool,
        rule: Rule,
        rng: &mut Rng,
        ctx: &str,
    ) -> Result<(), String> {
        let looked_blocked = self.at == Where::Waiting;
        if rule == Rule::RaiseForBlocked && looked_blocked && rng.below(2) == 0 {
            // (the wake lands between the look and the raise: the thread runs in its call again)
            self.at = Where::InCall;
        }
        assert!(self.s.suspend(at_user));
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
        match self.at {
            // (the attention kick: a thread in user code traps and reaches its return)
            Where::User => self.at_return(ctx)?,
            // (the wake by id: a sleeper runs its wait's loop once more; `AT_USER` wakes nobody)
            Where::Waiting if !at_user => self.at = Where::InCall,
            _ => {}
        }
        Ok(())
    }

    fn resumed(&mut self, r: Option<Resumed>, ctx: &str) -> Result<(), String> {
        let Some(Resumed::Running { clear, wake }) = r else {
            return Ok(());
        };
        let w = self.s.words();
        if clear {
            if self.sig == Words::default() {
                return Err(format!("{ctx}: cleared what was not up"));
            }
            self.sig = w;
        }
        if wake {
            match self.at {
                // (the park's wake: it stays parked until it runs)
                Where::Parked => {}
                Where::Held => self.at = Where::InCall,
                at => return Err(format!("{ctx}: a wake for a thread at {at:?}")),
            }
        }
        if !self.s.active() {
            // (the state goes with the last stop, as `part_resume` removes it)
            self.s = Suspend::new();
        }
        Ok(())
    }

    fn resume(&mut self, at_user: bool, rule: Rule, ctx: &str) -> Result<(), String> {
        let (before, was_held) = (self.s.count(at_user), self.at == Where::Held);
        let r = self.s.resume(at_user);
        if r.is_none() != (before == 0) {
            return Err(format!(
                "{ctx}: a resume answered {r:?} with a count of {before}"
            ));
        }
        if rule == Rule::HeldUntilBothZero && was_held && self.s.active() {
            // (a release from the call with a stop at the return still owed: its clear and its wake are dropped)
            return Ok(());
        }
        self.resumed(r, ctx)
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
            // its condition comes true, or an interrupt ends the wait
            Where::Waiting => self.at = Where::InCall,
            Where::Held => {}
            Where::Parked => {
                if !self.s.active() {
                    self.s.unparked();
                    self.at = Where::User;
                } else if self.s.park_pending() {
                    self.at_return(ctx)?;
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
        let at = self.at;
        let fail = |what: &str| {
            Err(format!(
                "{ctx}: {what} (thread at {at:?}, counts {} and {}, exception {}, signals {:?})",
                self.s.count(false),
                self.s.count(true),
                self.s.has_exception(),
                self.sig
            ))
        };
        if self.s.words() != self.sig {
            return fail("the state and the signals differ");
        }
        let stopped_somewhere = matches!(at, Where::Held | Where::Parked);
        if self.sig.suspended != (stopped_somewhere && self.s.active()) {
            return fail("SUSPENDED is wrong");
        }
        if self.sig.at_user && !(at == Where::Parked && self.s.active()) {
            return fail("STOPPED_AT_USER with the thread not stopped at its return");
        }
        if at == Where::Parked && self.counted() && !self.sig.at_user {
            return fail("parked for a count and STOPPED_AT_USER down");
        }
        if at == Where::Held && !self.s.may_block() {
            return fail("held in a call with nothing that stops it there: a lost wake");
        }
        if at == Where::User && self.s.active() {
            return fail("in user code while suspended");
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
            0 | 1 => {
                let at_user = rng.below(2) == 0;
                m.suspend(at_user, rule, &mut rng, &ctx)?
            }
            2 | 3 => m.resume(rng.below(2) == 0, rule, &ctx)?,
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
                            m.sig = m.s.words();
                        }
                        m.at = Where::InCall;
                        if m.sig != Words::default() {
                            return Err(format!("{ctx}: a killed thread runs on with a signal up"));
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
fn the_signals_follow_where_the_thread_is_stopped_under_both_counts() {
    for seed in 1..=4000u64 {
        run(seed, Rule::Strict).unwrap();
    }
    // the limit, each count its own
    let mut s = Suspend::new();
    for _ in 0..MAX_SUSPEND {
        assert!(s.suspend(false));
    }
    assert!(!s.suspend(false), "the count has a limit");
    assert_eq!(s.count(false), MAX_SUSPEND);
    assert!(s.suspend(true), "the other count is its own");
}

/// A job-control stop and a signal's stop do not undo each other: stopped in a call by job control, an `AT_USER` suspend, job control resumes, and the
/// thread goes on to its return and stops there.
#[test]
fn job_control_resumes_a_call_stopped_thread_that_a_signal_stop_then_parks() {
    let ctx = "sequence";
    let mut rng = Rng::new(1);
    let mut m = Machine::new();
    m.at = Where::Waiting;
    m.suspend(false, Rule::Strict, &mut rng, ctx).unwrap();
    assert_eq!(m.at, Where::InCall);
    assert!(m.s.may_block() && m.s.blocks());
    m.raise(ctx).unwrap();
    m.at = Where::Held;
    m.suspend(true, Rule::Strict, &mut rng, ctx).unwrap();
    m.check(ctx).unwrap();
    assert_eq!(m.at, Where::Held);
    m.resume(false, Rule::Strict, ctx).unwrap();
    m.check(ctx).unwrap();
    assert_eq!(
        m.at,
        Where::InCall,
        "released, though the at_user count is 1"
    );
    assert_eq!(m.sig, Words::default());
    m.at_return(ctx).unwrap();
    m.check(ctx).unwrap();
    assert_eq!(m.at, Where::Parked);
    assert_eq!(
        m.sig,
        Words {
            suspended: true,
            at_user: true
        }
    );
    m.resume(true, Rule::Strict, ctx).unwrap();
    m.check(ctx).unwrap();
    assert_eq!(m.sig, Words::default());
}

/// An exception that holds a thread at its return keeps both signals up after the counts drop: it has not left the stop.
#[test]
fn an_exception_keeps_a_stop_at_the_return_after_the_counts_drop() {
    let ctx = "exception";
    let mut rng = Rng::new(1);
    let mut m = Machine::new();
    m.s.stop_for_exception();
    m.at_return(ctx).unwrap();
    m.suspend(true, Rule::Strict, &mut rng, ctx).unwrap();
    m.resume(true, Rule::Strict, ctx).unwrap();
    m.check(ctx).unwrap();
    assert!(m.sig.suspended && m.sig.at_user);
    let r = m.s.release_exception();
    m.resumed(r, ctx).unwrap();
    m.check(ctx).unwrap();
    assert_eq!(m.sig, Words::default());
}

#[test]
fn raising_for_a_thread_found_blocked_is_caught() {
    let failed = (1..=300u64).any(|seed| run(seed, Rule::RaiseForBlocked).is_err());
    assert!(
        failed,
        "the oracle does not see a wake between the look and the raise"
    );
}

#[test]
fn a_resume_that_waits_for_both_counts_is_caught() {
    let failed = (1..=300u64).any(|seed| run(seed, Rule::HeldUntilBothZero).is_err());
    assert!(
        failed,
        "the oracle does not see a thread left held in its call"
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
                    let _ = owed_entry(&mut slot, &owed).suspend(rng.below(2) == 0);
                }
                2 | 3 => {
                    // thread_resume: the state goes when the count falls to 0 and no exception holds it
                    if let Some(s) = slot.as_mut() {
                        if let Some(Resumed::Running { .. }) = s.resume(rng.below(2) == 0) {
                            if !s.active() {
                                assert!(owed_remove(&mut slot, &owed).is_some(), "{ctx}");
                            }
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
