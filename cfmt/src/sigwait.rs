//! SGN2: what a blocking call does when a wait or a system call of it was interrupted: the table of `sig::block_on` (USER-VIEW-SPEC "EINTR",
//! OD454). Pure: the caller says what the kernel answered, what kind of call it is and what the handlers that ran (if any) asked for.

/// What the kernel answered.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Answer {
    /// INTERRUPTED from a wait (`object_wait`, `port_wait`, a futex): nothing was asked of anybody.
    Wait,
    /// NOT_DELIVERED: the call was taken back before the server read it.
    NotDelivered,
    /// INTERRUPTED with the call kept: the server has the request.
    Kept,
}

/// What ran while the thread was interrupted.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Ran {
    /// No handler (nothing, or a stop and continue, or an ignored signal).
    Nothing,
    /// Handlers, every one with `SA_RESTART`.
    Restart,
    /// At least one handler without `SA_RESTART`.
    NoRestart,
}

/// What kind of call was interrupted.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Call {
    /// A call that `SA_RESTART` restarts (a read, a write, a lock of a record, `waitpid`, an accept, ...).
    Restartable,
    /// A wait that no handler restarts (`pause`, `sigsuspend`, `poll`, the sleeps, `sem_wait`): any handler is `EINTR`.
    Never,
    /// A call that never ends in `EINTR`: `MakeRoom` (OD454), a clean-up, a request of a libc call that has already had an effect.
    Whole,
}

/// What to do.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Step {
    /// Wait again, to the same absolute deadline.
    WaitAgain,
    /// Make the request again.
    Send,
    /// `channel_call_resume`: wait for the answer of the request the server has.
    Resume,
    /// Fail with `EINTR`.
    Eintr,
}

pub const fn step(answer: Answer, call: Call, ran: Ran) -> Step {
    let again = match answer {
        Answer::Kept => return Step::Resume,
        Answer::NotDelivered => Step::Send,
        Answer::Wait => Step::WaitAgain,
    };
    let fails = match (call, ran) {
        (Call::Whole, _) | (_, Ran::Nothing) => false,
        (Call::Restartable, Ran::Restart) => false,
        (Call::Restartable, Ran::NoRestart) | (Call::Never, _) => true,
    };
    if fails {
        Step::Eintr
    } else {
        again
    }
}

/// What to do with a call that answered NO_MEMORY (WN6): with its id it was delivered and is kept, the kernel having had no room to take the reply.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Short {
    /// `channel_call_resume`, which sends nothing.
    Resume,
    /// ENOMEM, the call staying kept: nothing may take its request for unsent, or send it again.
    Kept,
    /// ENOMEM as answered: there is no kept call.
    Fail,
}

/// `id`: the answer carried the call's id. `kept`: the thread was following a kept call of this request. `resumed`: it was already resumed once
/// for want of memory (it is not resumed again: no loop on a heap that stays full).
pub const fn short_of_memory(id: bool, kept: bool, resumed: bool) -> Short {
    match (id, kept, resumed) {
        (true, _, false) => Short::Resume,
        (true, _, true) | (false, true, _) => Short::Kept,
        (false, false, _) => Short::Fail,
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn a_call_kept_for_want_of_memory_is_resumed_once_and_never_sent_again() {
        use super::{short_of_memory, Short};
        // the first NO_MEMORY with an id, from the call or from a resume of an interrupted one
        assert_eq!(short_of_memory(true, false, false), Short::Resume);
        assert_eq!(short_of_memory(true, true, false), Short::Resume);
        // the second
        assert_eq!(short_of_memory(true, true, true), Short::Kept);
        // the resume refused at its own entry: no id, the call still kept
        assert_eq!(short_of_memory(false, true, true), Short::Kept);
        assert_eq!(short_of_memory(false, true, false), Short::Kept);
        // refused before anything was sent
        assert_eq!(short_of_memory(false, false, false), Short::Fail);
    }

    use super::Answer::*;
    use super::Call::*;
    use super::Ran::*;
    use super::Step::*;
    use super::{step, Answer, Call, Ran, Step};

    fn cell(a: Answer, c: Call, r: Ran, want: Step) {
        assert_eq!(step(a, c, r), want, "{a:?} {c:?} {r:?}");
    }

    #[test]
    fn a_wait_that_is_restartable() {
        cell(Wait, Restartable, Nothing, WaitAgain);
        cell(Wait, Restartable, Restart, WaitAgain);
        cell(Wait, Restartable, NoRestart, Eintr);
    }

    #[test]
    fn a_wait_that_no_handler_restarts() {
        cell(Wait, Never, Nothing, WaitAgain);
        cell(Wait, Never, Restart, Eintr);
        cell(Wait, Never, NoRestart, Eintr);
    }

    #[test]
    fn a_wait_that_never_fails() {
        cell(Wait, Whole, Nothing, WaitAgain);
        cell(Wait, Whole, Restart, WaitAgain);
        cell(Wait, Whole, NoRestart, WaitAgain);
    }

    #[test]
    fn a_request_the_server_never_read() {
        cell(NotDelivered, Restartable, Nothing, Send);
        cell(NotDelivered, Restartable, Restart, Send);
        cell(NotDelivered, Restartable, NoRestart, Eintr);
        // (a request of a wait that is never restarted: the handler alone ends it)
        cell(NotDelivered, Never, Nothing, Send);
        cell(NotDelivered, Never, Restart, Eintr);
        cell(NotDelivered, Never, NoRestart, Eintr);
        cell(NotDelivered, Whole, Nothing, Send);
        cell(NotDelivered, Whole, Restart, Send);
        cell(NotDelivered, Whole, NoRestart, Send);
    }

    #[test]
    fn a_request_the_server_has_is_followed_to_its_end() {
        for c in [Restartable, Never, Whole] {
            for r in [Nothing, Restart, NoRestart] {
                cell(Kept, c, r, Resume);
            }
        }
    }
}
