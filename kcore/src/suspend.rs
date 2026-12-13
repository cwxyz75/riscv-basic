//! The suspend count of one thread (EX1, KERNEL-V1-SPEC 3.6; strict since OLF4): `thread_suspend` raises it, `thread_resume` lowers it, and the thread
//! runs only while it is 0. The machine around it decides *where* the thread is and calls the matching event; this type says what each event means:
//! whether the SUSPENDED signal rises or falls, and whether a stopped thread must be woken.
//!
//! **SUSPENDED is up only while the thread has actually stopped**: parked at the return to user mode, or stopped inside a blocking call. The thread
//! records its own stop (`return_to_user`, `blocks`); a suspender raises only for a thread that is parked already (it calls `return_to_user` for it).
//!
//! * A thread stops at its next return to user mode (`return_to_user`): it parks and SUSPENDED rises.
//! * A thread blocked in a call is woken to the head of its wait's loop, where it stops (`blocks`) and sleeps until resumed. Its call is not ended.
//! * `resume` lowering the count to 0 drops SUSPENDED, and a thread that is stopped is woken.
//! * A resume of a thread that is not suspended is an error, and never loses a wake: whatever the order of the events, a thread whose count
//!   is 0 is not stopped once the machine has acted on the answers.

/// How many suspends one thread may hold.
pub const MAX_SUSPEND: u32 = 1 << 20;

/// What `resume` did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Resumed {
    /// The count fell but is still above 0.
    Still,
    /// The count fell to 0: SUSPENDED falls if it was up, and `wake` says a stopped thread (parked, or in its call) is to be woken.
    Running { clear: bool, wake: bool },
}

/// What `return_to_user` says.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AtReturn {
    /// Count 0: go on to user mode.
    Run,
    /// Park here. `raise`: SUSPENDED rises now (it was not up).
    Park { raise: bool },
}

/// The suspend state of a thread.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct Suspend {
    count: u32,
    /// Stopped for an exception (EX2), apart from the count: `thread_resume` does not release it, only the exception's resolution does.
    exc: bool,
    /// SUSPENDED is up: the thread has stopped (parked, or in its call).
    stopped: bool,
    /// The thread is parked at the return to user mode (and must be woken to leave it).
    parked: bool,
    /// The thread is stopped inside a blocking call (and must be woken to go on with it). Its registers are not writable: the call writes its reply.
    held: bool,
}

impl Suspend {
    pub const fn new() -> Suspend {
        Suspend {
            count: 0,
            exc: false,
            stopped: false,
            parked: false,
            held: false,
        }
    }

    /// Is the thread to stay stopped: its count is above 0 or it has an exception pending?
    pub fn active(&self) -> bool {
        self.count > 0 || self.exc
    }

    /// The suspend count.
    pub fn count(&self) -> u32 {
        self.count
    }

    /// Is SUSPENDED up?
    pub fn stopped(&self) -> bool {
        self.stopped
    }

    /// Is the thread parked at the return to user mode?
    pub fn parked(&self) -> bool {
        self.parked
    }

    /// `thread_suspend`: the count goes up. It raises nothing by itself: a thread that is not parked raises SUSPENDED itself at its stop point.
    /// False when the count is at its limit (nothing changed).
    pub fn suspend(&mut self) -> bool {
        if self.count >= MAX_SUSPEND {
            return false;
        }
        self.count = self.count.saturating_add(1);
        true
    }

    /// `thread_resume`: `None` when the count is 0 (BAD_STATE).
    pub fn resume(&mut self) -> Option<Resumed> {
        if self.count == 0 {
            return None;
        }
        self.count = self.count.saturating_sub(1);
        if self.active() {
            return Some(Resumed::Still);
        }
        Some(self.run())
    }

    /// Nothing holds the thread any more: what falls and whom to wake.
    fn run(&mut self) -> Resumed {
        let (clear, wake) = (self.stopped, self.parked || self.held);
        self.stopped = false;
        self.parked = false;
        self.held = false;
        Resumed::Running { clear, wake }
    }

    /// Does a thread at the head of a wait's loop stop there: its count is above 0 and it has no exception pending? (One that faulted is on its way to
    /// the park its fault ends in, where its handler may write its registers; stopped in a call it could not.)
    pub fn may_block(&self) -> bool {
        self.count > 0 && !self.exc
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
        let raise = !self.stopped;
        self.stopped = true;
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

    /// A parked thread was woken and found the count 0 (or was killed): it leaves the return to user mode.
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
