//! A child's stops, as the library records them for `waitpid(WUNTRACED, WCONTINUED)` (EPL1).
//!
//! **What tells of them.** The process's port binds each child's STOPPED signal edge-triggered: a packet for every time it comes up
//! (several not yet taken are one). A set's port (`poll` and epoll) binds it too, to wake its sleeper, and may be the first to say so.
//! A child going on is told by the same bindings (NR13): the process's RESUMED signal, in their mask, rises when it goes on, so the level of STOPPED
//! is looked at ([`Stops::look`]) when a packet comes, and nobody asks a stopped child whether it has gone on.

/// What `waitpid` may be told.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Report {
    Stopped,
    Continued,
}

#[derive(Clone, Copy, Default, PartialEq, Eq, Debug)]
pub struct Stops {
    stopped: bool,
    /// The stop was reported to `waitpid`, and the going on after it was not yet.
    seen: bool,
    /// A set's port recorded a stop whose packet is still on the process's port.
    ahead: bool,
}

impl Stops {
    /// Stopped, as last recorded.
    pub fn stopped(&self) -> bool {
        self.stopped
    }

    /// The stop was reported and the going on after it was not yet.
    pub fn seen(&self) -> bool {
        self.seen
    }

    /// Is there anything left to look at or to report?
    pub fn held(&self) -> bool {
        self.stopped || self.seen
    }

    fn record(&mut self) {
        self.stopped = true;
        self.seen = false;
    }

    /// The process's port gave a stop's packet, and `up` is the child's STOPPED signal now: true if it tells of a stop not told of
    /// before (`SIGCHLD`). One that finds the child recorded as stopped is a new stop (it went on and stopped again with nobody
    /// looking), unless a set's port recorded this one already. A stop the child has already gone on from is not recorded:
    /// there is nothing for `waitpid` to report, and what was waiting to be reported stays.
    pub fn heard_by_process(&mut self, up: bool) -> bool {
        if core::mem::take(&mut self.ahead) && (self.stopped || !up) {
            return false;
        }
        if up {
            self.record();
        }
        true
    }

    /// A set's port gave a stop's packet, and `up` is the child's STOPPED signal now: true if that records a stop.
    pub fn heard_by_set(&mut self, up: bool) -> bool {
        if self.stopped || !up {
            return false;
        }
        self.record();
        self.ahead = true;
        true
    }

    /// The child's STOPPED signal is `up`: true if it has gone on since the stop recorded.
    pub fn look(&mut self, up: bool) -> bool {
        if !self.stopped || up {
            return false;
        }
        self.stopped = false;
        true
    }

    /// What `waitpid(WUNTRACED)` is told, once: the stop, or the going on after a stop that was reported (`continued`:
    /// `WCONTINUED`; a `waitpid` without it leaves the going on to be told).
    pub fn report(&mut self, continued: bool) -> Option<Report> {
        if self.stopped && !self.seen {
            self.seen = true;
            return Some(Report::Stopped);
        }
        if !self.stopped && self.seen && continued {
            self.seen = false;
            return Some(Report::Continued);
        }
        None
    }
}
