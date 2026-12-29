//! The suspend counts of one thread (EX1, SGN1, KERNEL-V1-SPEC 3.6; strict since OLF4). There are **two**: `thread_suspend` with no flag raises the
//! **anywhere** count, with `AT_USER` the **at_user** count, and `thread_resume` lowers the one its flag names. No user code of the thread runs while either
//! is above 0. The machine around this type decides *where* the thread is and calls the matching event; the type says what each event means: which of the
//! two signals rise or fall ([`Suspend::words`]), and whether a stopped thread must be woken.
//!
//! **Who parks where.** The head of a blocking call's wait stops the thread only while the anywhere count is above 0 ([`Suspend::may_block`]): the
//! at_user count is invisible there, so a sleeper with only that stop pending sleeps on. The return to user mode parks it while either is above 0.
//!
//! **SUSPENDED** is up only while the thread has actually stopped: parked at the return to user mode, or stopped inside a blocking call.
//! **STOPPED_AT_USER** is up only while it is parked at the return, raised by that park while a count is above 0 (an exception's stop alone raises
//! SUSPENDED only). The thread records its own stop (`return_to_user`, `blocks`); a suspender raises only for a thread that is parked already (it calls
//! `return_to_user` for it).
//!
//! * A thread stops at its next return to user mode (`return_to_user`): it parks and the signals rise.
//! * A thread blocked in a call with the anywhere count above 0 is woken to the head of its wait's loop, where it stops (`blocks`) and sleeps until
//!   resumed. Its call is not ended.
//! * `resume` lowering the anywhere count to 0 releases a thread stopped in its call, **whatever the at_user count**: it goes on to its return and parks
//!   there. So a job-control stop and a signal's stop never undo each other.
//! * `resume` lowering both counts to 0 drops the signals, and a thread that is stopped is woken.
//! * A resume of a count that is 0 is an error, and never loses a wake: whatever the order of the events, a thread is not left stopped where the counts
//!   do not stop it once the machine has acted on the answers.

/// How many suspends of one kind one thread may hold.
pub const MAX_SUSPEND: u32 = 1 << 20;

/// The two signals of a thread's stop, as they stand: SUSPENDED and STOPPED_AT_USER.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct Words {
    pub suspended: bool,
    pub at_user: bool,
}

/// What `resume` did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Resumed {
    /// The thread stays where it is (stopped or not).
    Still,
    /// A stop ended: `clear` says signals that were up have fallen ([`Suspend::words`] says how they stand), `wake` says a stopped thread (parked, or
    /// held in its call) is to be woken. The counts may still be above 0 (a thread released from its call with a stop at its return owed):
    /// [`Suspend::active`] says whether the state can go.
    Running { clear: bool, wake: bool },
}

/// What `return_to_user` says.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AtReturn {
    /// Nothing holds the thread: go on to user mode.
    Run,
    /// Park here. `raise`: a signal rises now (it was not up).
    Park { raise: bool },
}

/// The suspend state of a thread.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct Suspend {
    /// The count of `thread_suspend` with no flag: stops the thread wherever it is.
    anywhere: u32,
    /// The count of `thread_suspend` with `AT_USER`: stops the thread at its return to user mode only.
    at_user: u32,
    /// Stopped for an exception (EX2), apart from the counts: `thread_resume` does not release it, only the exception's resolution does.
    exc: bool,
    /// SUSPENDED is up: the thread has stopped (parked, or in its call).
    stopped: bool,
    /// STOPPED_AT_USER is up: the thread is parked at the return, for a count.
    stopped_at_user: bool,
    /// The thread is parked at the return to user mode (and must be woken to leave it).
    parked: bool,
    /// The thread is stopped inside a blocking call (and must be woken to go on with it). Its registers are not writable: the call writes its reply.
    held: bool,
}

impl Suspend {
    pub const fn new() -> Suspend {
        Suspend {
            anywhere: 0,
            at_user: 0,
            exc: false,
            stopped: false,
            stopped_at_user: false,
            parked: false,
            held: false,
        }
    }

    /// Is the thread to stay out of user mode: a count is above 0 or it has an exception pending?
    pub fn active(&self) -> bool {
        self.counted() || self.exc
    }

    /// Is a count above 0?
    fn counted(&self) -> bool {
        self.anywhere > 0 || self.at_user > 0
    }

    /// The suspend count of one kind (`at_user`: the `AT_USER` one).
    pub fn count(&self, at_user: bool) -> u32 {
        if at_user {
            self.at_user
        } else {
            self.anywhere
        }
    }

    /// Is SUSPENDED up?
    pub fn stopped(&self) -> bool {
        self.stopped
    }

    /// The two signals as they stand.
    pub fn words(&self) -> Words {
        Words {
            suspended: self.stopped,
            at_user: self.stopped_at_user,
        }
    }

    /// Is the thread parked at the return to user mode?
    pub fn parked(&self) -> bool {
        self.parked
    }

    /// `thread_suspend`: a count goes up. It raises nothing by itself: a thread that is not parked raises its signals itself at its stop point.
    /// False when that count is at its limit (nothing changed).
    pub fn suspend(&mut self, at_user: bool) -> bool {
        let count = if at_user {
            &mut self.at_user
        } else {
            &mut self.anywhere
        };
        if *count >= MAX_SUSPEND {
            return false;
        }
        *count = count.saturating_add(1);
        true
    }

    /// `thread_resume`: `None` when the named count is 0 (BAD_STATE).
    pub fn resume(&mut self, at_user: bool) -> Option<Resumed> {
        let count = if at_user {
            &mut self.at_user
        } else {
            &mut self.anywhere
        };
        *count = count.checked_sub(1)?;
        if !self.active() {
            return Some(self.run());
        }
        // (a thread stopped in its call for the anywhere count goes on when that count is 0, whatever stops it at its return)
        if self.held && self.anywhere == 0 {
            self.held = false;
            let clear = core::mem::take(&mut self.stopped);
            return Some(Resumed::Running { clear, wake: true });
        }
        Some(Resumed::Still)
    }

    /// Nothing holds the thread any more: what falls and whom to wake.
    fn run(&mut self) -> Resumed {
        let (clear, wake) = (
            self.stopped || self.stopped_at_user,
            self.parked || self.held,
        );
        self.stopped = false;
        self.stopped_at_user = false;
        self.parked = false;
        self.held = false;
        Resumed::Running { clear, wake }
    }

    /// Does a thread at the head of a wait's loop stop there: its anywhere count is above 0 and it has no exception pending? (One that faulted is on its
    /// way to the park its fault ends in, where its handler may write its registers; stopped in a call it could not. The at_user count does not stop it
    /// here, so a sleeper with only that stop pending neither wakes nor spins.)
    pub fn may_block(&self) -> bool {
        self.anywhere > 0 && !self.exc
    }

    /// Does a thread at a wait's head owe a stop it has not recorded ([`Suspend::may_block`], SUSPENDED not up)?
    pub fn head_pending(&self) -> bool {
        self.may_block() && !self.stopped
    }

    /// Does a parked thread owe a signal it has not raised (a resume and a new suspend came before it ran)?
    pub fn park_pending(&self) -> bool {
        self.active() && (!self.stopped || (self.counted() && !self.stopped_at_user))
    }

    /// The thread, inside a blocking call, is at the head of its wait's loop: it stops there if [`Suspend::may_block`]. Returns whether SUSPENDED
    /// rises now.
    pub fn blocks(&mut self) -> bool {
        if !self.may_block() {
            return false;
        }
        self.held = true;
        let raise = !self.stopped;
        self.stopped = true;
        raise
    }

    /// A thread held in its call was killed: it goes on to its end, writing its call's reply on the way, so it is stopped no longer. Returns whether
    /// SUSPENDED falls.
    pub fn abandon_held(&mut self) -> bool {
        if !self.held {
            return false;
        }
        self.held = false;
        core::mem::take(&mut self.stopped)
    }

    /// The thread reached the return to user mode.
    pub fn return_to_user(&mut self) -> AtReturn {
        if !self.active() {
            return AtReturn::Run;
        }
        let raise = !self.stopped || (self.counted() && !self.stopped_at_user);
        self.stopped = true;
        self.stopped_at_user |= self.counted();
        self.parked = true;
        AtReturn::Park { raise }
    }

    /// The thread took an exception (EX2): it stays stopped until `release_exception`, whatever `thread_suspend` and `thread_resume` do. It raises
    /// nothing by itself: the faulting thread parks and raises.
    pub fn stop_for_exception(&mut self) {
        self.exc = true;
    }

    /// The exception was resolved with RETRY. `None` when there was none; otherwise as `resume`.
    pub fn release_exception(&mut self) -> Option<Resumed> {
        if !self.exc {
            return None;
        }
        self.exc = false;
        if self.active() {
            return Some(Resumed::Still);
        }
        Some(self.run())
    }

    /// Has the thread an exception pending?
    pub fn has_exception(&self) -> bool {
        self.exc
    }

    /// A parked thread was woken and found nothing holding it (or was killed): it leaves the return to user mode.
    pub fn unparked(&mut self) {
        self.parked = false;
    }
}

/// The thread's suspend state, made if it has none, with its **`stop_owed` flag** (TTB3) set in the same step: the flag is `slot.is_some()`, written with
/// `Release` by the holder of the thread's lock whenever the slot changes, and read with no lock by the thread itself (its return to user mode and its waits, in
/// place of the global count of suspended threads).
pub fn owed_entry<'a>(
    slot: &'a mut Option<Suspend>,
    owed: &crate::sync::AtomicBool,
) -> &'a mut Suspend {
    if slot.is_none() {
        owed.store(true, crate::sync::Ordering::Release);
    }
    slot.get_or_insert_with(Suspend::new)
}

/// Drop the thread's suspend state and clear its `stop_owed` flag in the same step (`Release`); the state that was there.
pub fn owed_remove(slot: &mut Option<Suspend>, owed: &crate::sync::AtomicBool) -> Option<Suspend> {
    let had = slot.take();
    if had.is_some() {
        owed.store(false, crate::sync::Ordering::Release);
    }
    had
}
