//! EX1: the suspend count against a model of the machine around it. A thread is running user code, inside a call (possibly blocked) or parked at
//! the return to user mode; random `thread_suspend`, `thread_resume`, traps, calls that block, waits that end and kills. After every step:
//! SUSPENDED is up exactly when the count is above 0 and the thread has stopped (parked, or blocked in a call); a parked thread has a count
//! above 0; a resume to 0 leaves nothing parked (no lost wake: the machine that acts on the answer wakes the thread); a thread whose count is
//! 0 runs.
use kcore::suspend::{owed_entry, owed_remove, AtReturn, Resumed, Suspend, MAX_SUSPEND};
use std::sync::atomic::{AtomicBool, Ordering};

mod common;
use common::Rng;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Where {
    User,
    /// in a call that is running (not blocked)
    InCall,
    /// in a call, blocked
    Blocked,
    Parked,
}

#[test]
fn the_suspend_count_never_loses_a_wake_and_raises_the_signal_exactly_when_stopped() {
    for seed in 1..=300u64 {
        let mut rng = Rng::new(seed);
        let mut s = Suspend::new();
        let mut at = Where::User;
        let mut signal = false;
        for step in 0..300 {
            let ctx = format!("seed {seed} step {step} at {at:?}");
            match rng.below(9) {
                0 | 1 => {
                    // thread_suspend: a thread blocked in a call has stopped at once
                    let blocked = at == Where::Blocked;
                    let raise = s.suspend(blocked).unwrap();
                    if raise {
                        assert!(!signal, "{ctx}: raised twice");
                        signal = true;
                    }
                }
                2 | 3 => match s.resume() {
                    None => assert_eq!(s.count(), 0, "{ctx}: a resume with a count"),
                    Some(Resumed::Still) => assert!(s.active()),
                    Some(Resumed::Running { clear, wake }) => {
                        assert_eq!(s.count(), 0);
                        if clear {
                            assert!(signal, "{ctx}: cleared what was not up");
                            signal = false;
                        }
                        if wake {
                            assert_eq!(
                                at,
                                Where::Parked,
                                "{ctx}: a wake for a thread that is not parked"
                            );
                            at = Where::User;
                        }
                    }
                },
                4 => match at {
                    // a trap and its return to user mode
                    Where::User | Where::InCall => match s.return_to_user() {
                        AtReturn::Run => at = Where::User,
                        AtReturn::Park { raise } => {
                            if raise {
                                assert!(!signal, "{ctx}: raised twice");
                                signal = true;
                            }
                            at = Where::Parked;
                        }
                    },
                    _ => {}
                },
                5 => match at {
                    // a call that blocks
                    Where::User => at = Where::InCall,
                    Where::InCall => {
                        if s.blocks() {
                            assert!(!signal);
                            signal = true;
                        }
                        at = Where::Blocked;
                    }
                    // the wait ends: the call returns, through the return to user mode
                    Where::Blocked => match s.return_to_user() {
                        AtReturn::Run => at = Where::User,
                        AtReturn::Park { raise } => {
                            if raise {
                                signal = true;
                            }
                            at = Where::Parked;
                        }
                    },
                    Where::Parked => {}
                },
                7 => {
                    // an exception stops the thread (only a thread that is running user code, or in a call, takes one)
                    if !s.has_exception() && matches!(at, Where::User | Where::InCall) {
                        if s.stop_for_exception(false) {
                            panic!("{ctx}: raised by a thread that is not blocked");
                        }
                        // the faulting thread parks as it returns
                        match s.return_to_user() {
                            AtReturn::Run => panic!("{ctx}: an exception must park"),
                            AtReturn::Park { raise } => {
                                if raise {
                                    signal = true;
                                }
                                at = Where::Parked;
                            }
                        }
                    }
                }
                8 => match s.release_exception() {
                    None => assert!(!s.has_exception(), "{ctx}"),
                    Some(Resumed::Still) => assert!(s.active(), "{ctx}"),
                    Some(Resumed::Running { clear, wake }) => {
                        assert!(!s.active(), "{ctx}");
                        if clear {
                            assert!(signal, "{ctx}");
                            signal = false;
                        }
                        if wake {
                            assert_eq!(at, Where::Parked, "{ctx}");
                            at = Where::User;
                        }
                    }
                },
                _ => {
                    // killed while parked or blocked: it leaves without a wake
                    if at == Where::Parked && rng.below(8) == 0 {
                        s.unparked();
                        at = Where::User;
                        // (the thread ends: the model starts a new one)
                        s = Suspend::new();
                        signal = false;
                    }
                }
            }
            assert_eq!(
                s.stopped(),
                signal,
                "{ctx}: the signal is the stopped state"
            );
            if signal {
                assert!(
                    s.active(),
                    "{ctx}: stopped while not suspended or in an exception"
                );
            }
            if at == Where::Parked {
                assert!(
                    s.active() && s.parked() && signal,
                    "{ctx}: parked without a reason"
                );
            }
            if !s.active() {
                assert!(
                    at != Where::Parked,
                    "{ctx}: a thread with count 0 is parked: a lost wake"
                );
                assert!(!signal);
            }
            if at == Where::Blocked && s.active() {
                // (a blocked thread with a suspend counts as stopped: it was either raised by the suspend or by `blocks`)
                assert!(signal, "{ctx}: blocked with a count and not stopped");
            }
        }
    }
    // the limit
    let mut s = Suspend::new();
    for _ in 0..MAX_SUSPEND {
        assert!(s.suspend(false).is_some());
    }
    assert_eq!(s.suspend(false), None, "the count has a limit");
    assert_eq!(s.count(), MAX_SUSPEND);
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
                    let blocked = rng.below(2) == 0;
                    let _ = owed_entry(&mut slot, &owed).suspend(blocked);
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
                    let _ = owed_entry(&mut slot, &owed).stop_for_exception(false);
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
                    // the return to user mode, and a block in a call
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
