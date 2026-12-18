//! The sequencer of a long read (AVR3, OD416, S4-SPEC amendment of 2026-12-16 item 4).
//!
//! A read request (`vmo_read_async`) is at most `MAX_MSG_BYTES` long and waits for one page at a time in the kernel; a longer read is a **sequence** of requests, and
//! this is the part of it that is pure: [`Plan`] turns "read `[offset, offset + len)`" into the requests, **one outstanding at a time** (what a client is charged for
//! one read is one buffer, never a number of them), and says after each completion what is next: issue the next, done, or failed with the outcome.
//!
//! A plan is four words and allocates nothing, ever: each step is a few comparisons, so the work of a step does not depend on the length of the read.

use abi::limits::MAX_MSG_BYTES;
use abi::status::Status;

/// What a caller does next.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Step {
    /// Make a request for `len` bytes (1 to `MAX_MSG_BYTES`) at `offset`, and call [`Plan::complete`] when it is complete.
    Issue { offset: u64, len: u64 },
    /// A request is outstanding: nothing to do until it completes.
    Wait,
    /// Every byte has been read.
    Done,
    /// The read ended with this outcome (a status code, never 0); no more requests are made.
    Failed(i32),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum State {
    Idle,
    /// A request of this many bytes is out.
    Out(u64),
    Failed(i32),
}

/// The requests of one read, one at a time.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Plan {
    /// The next byte to ask for.
    next: u64,
    /// One past the last byte of the read.
    end: u64,
    state: State,
}

impl Plan {
    /// A plan for `len` bytes from `offset`; `None` if the range wraps. A length of 0 is a plan that is done at once.
    pub fn new(offset: u64, len: u64) -> Option<Plan> {
        Some(Plan {
            next: offset,
            end: offset.checked_add(len)?,
            state: State::Idle,
        })
    }

    /// The bytes not yet read (including those of an outstanding request).
    pub fn remaining(&self) -> u64 {
        self.end.saturating_sub(self.next)
    }

    /// What to do now. [`Step::Issue`] is given once per request, when none is outstanding; asked again before [`Plan::complete`] the answer is [`Step::Wait`].
    pub fn poll(&mut self) -> Step {
        match self.state {
            State::Failed(c) => Step::Failed(c),
            State::Out(_) => Step::Wait,
            State::Idle => {
                let left = self.end.saturating_sub(self.next);
                if left == 0 {
                    return Step::Done;
                }
                let len = left.min(MAX_MSG_BYTES as u64);
                let offset = self.next;
                self.state = State::Out(len);
                Step::Issue { offset, len }
            }
        }
    }

    /// The outstanding request is complete with `outcome` (0 for OK, else the status of its failure) and `got` bytes. A failure ends the plan with that outcome; so does a
    /// completion with fewer or more bytes than the request asked for (the kernel's answer for an OK read is the whole length), and a completion with no request outstanding
    /// (a caller's bug is a failure, never a second request). A plan that has failed stays failed.
    pub fn complete(&mut self, outcome: i32, got: usize) {
        let State::Out(len) = self.state else {
            if self.state == State::Idle {
                self.state = State::Failed(Status::InvalidArgs.code());
            }
            return;
        };
        self.state = if outcome != 0 {
            State::Failed(outcome)
        } else if got as u64 != len {
            State::Failed(Status::InvalidArgs.code())
        } else {
            self.next = self.next.saturating_add(len);
            State::Idle
        };
    }
}
