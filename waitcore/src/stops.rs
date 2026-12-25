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
        if !up {
            // (the stop is over, and its going on is `heard_resume`'s: this packet is for nothing left to tell)
            return false;
        }
        self.record();
        true
    }

    /// A packet came and the child's RESUMED signal is up while STOPPED is not: true if that is the going on of the stop recorded (`SIGCHLD`). It is the
    /// one way a going on is heard (NR13), by whichever port gets there first, and it settles the stop: a packet of the same stop that comes later, from
    /// the other port, tells of nothing (`ahead` is cleared).
    pub fn heard_resume(&mut self) -> bool {
        self.ahead = false;
        self.look(false)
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

    /// What `waitpid(WUNTRACED)` would be told, and nothing changed: `waitid(WNOWAIT)`'s look (DSC5).
    pub fn peek(&self, continued: bool) -> Option<Report> {
        if self.stopped && !self.seen {
            return Some(Report::Stopped);
        }
        if !self.stopped && self.seen && continued {
            return Some(Report::Continued);
        }
        None
    }

    /// What `waitpid(WUNTRACED)` is told, once: the stop, or the going on after a stop that was reported (`continued`:
    /// `WCONTINUED`; a `waitpid` without it leaves the going on to be told).
    pub fn report(&mut self, continued: bool) -> Option<Report> {
        let r = self.peek(continued);
        match r {
            Some(Report::Stopped) => self.seen = true,
            Some(Report::Continued) => self.seen = false,
            None => {}
        }
        r
    }
}
