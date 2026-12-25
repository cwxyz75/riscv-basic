//! A child's stops as the library records them, against a model of what Linux's `waitpid(WUNTRACED)` reports (EPL1 follow-up): every
//! order of the child stopping and going on, the two ports telling of a stop, a look at its level and a `waitpid`, to a bounded length.

use waitcore::stops::{Report, Stops};

#[derive(Clone, Copy, Debug)]
enum Ev {
    /// The child is stopped (nothing if it is stopped).
    Stop,
    /// It goes on (nothing if it runs).
    Cont,
    /// The process's port gives its packet (the two packets are coalesced by each port).
    Port,
    /// A set's own port gives its packet.
    Set,
    /// Its level is looked at.
    Look,
    /// `waitpid(WUNTRACED)`, with `WCONTINUED` or without: it takes what is on the process's port and looks first.
    Wait(bool),
}

const EVENTS: [Ev; 7] = [
    Ev::Stop,
    Ev::Cont,
    Ev::Port,
    Ev::Set,
    Ev::Look,
    Ev::Wait(false),
    Ev::Wait(true),
];

/// Linux: one report waits at most, the newest; a continue takes back a stop not yet reported.
#[derive(Clone, Copy, Default)]
struct Model {
    stopped: bool,
    report: Option<Report>,
}

#[derive(Clone, Copy, Default)]
struct World {
    model: Model,
    lib: Stops,
    port: bool,
    set: bool,
    /// The latest stop was reported.
    told: bool,
}

impl World {
    fn step(&mut self, e: Ev, trace: &[Ev]) {
        match e {
            Ev::Stop if !self.model.stopped => {
                self.model = Model {
                    stopped: true,
                    report: Some(Report::Stopped),
                };
                self.port = true;
                self.set = true;
                self.told = false;
            }
            Ev::Cont if self.model.stopped => {
                self.model = Model {
                    stopped: false,
                    report: Some(Report::Continued),
                };
            }
            Ev::Port if self.port => {
                self.port = false;
                let before = self.lib;
                self.lib.heard_by_process(self.model.stopped);
                self.running_is_not_recorded(before, trace);
            }
            Ev::Set if self.set => {
                self.set = false;
                let before = self.lib;
                self.lib.heard_by_set(self.model.stopped);
                self.running_is_not_recorded(before, trace);
            }
            Ev::Look => {
                self.lib.look(self.model.stopped);
            }
            Ev::Wait(continued) => {
                self.step(Ev::Port, trace);
                self.step(Ev::Look, trace);
                // (DSC5: `waitid(WNOWAIT)` looks and changes nothing; what it saw is what the report that follows tells)
                let (stopped, seen) = (self.lib.stopped(), self.lib.seen());
                let peeked = self.lib.peek(continued);
                assert_eq!(
                    (self.lib.stopped(), self.lib.seen()),
                    (stopped, seen),
                    "a peek changed the record: {trace:?}"
                );
                let got = self.lib.report(continued);
                assert_eq!(peeked, got, "a peek and the report disagree: {trace:?}");
                let want = match self.model.report {
                    Some(Report::Stopped) => Some(Report::Stopped),
                    Some(Report::Continued) if continued => Some(Report::Continued),
                    _ => None,
                };
                if want == Some(Report::Stopped) {
                    assert_eq!(got, want, "a stop was lost: {trace:?}");
                } else if want == Some(Report::Continued) && self.told {
                    assert_eq!(got, want, "a going on was lost: {trace:?}");
                } else {
                    // (a continue may go unreported, when nothing saw the stop before it: never one that did not happen)
                    assert!(
                        got.is_none() || got == want,
                        "got {got:?}, want {want:?}: {trace:?}"
                    );
                }
                if got.is_some() {
                    self.model.report = None;
                }
                if got == Some(Report::Stopped) {
                    self.told = true;
                }
            }
            _ => {}
        }
    }

    /// A packet that arrives when the child runs again records no stop and takes no report away.
    fn running_is_not_recorded(&self, before: Stops, trace: &[Ev]) {
        if !self.model.stopped {
            assert_eq!(
                (self.lib.stopped(), self.lib.seen()),
                (before.stopped(), before.seen()),
                "a stop recorded for a running child: {trace:?}"
            );
        }
    }
}

fn walk(w: World, trace: &mut Vec<Ev>, left: usize) {
    if left == 0 {
        return;
    }
    for e in EVENTS {
        let mut next = w;
        trace.push(e);
        next.step(e, trace);
        walk(next, trace, left - 1);
        trace.pop();
    }
}

#[test]
fn every_order_reports_each_stop_once() {
    walk(World::default(), &mut Vec::new(), 9);
}

/// The case EPL1's review suspected: the parent's own `SIGCONT` and `SIGSTOP` after a reported stop.
#[test]
fn a_second_stop_is_reported() {
    let mut w = World::default();
    let t = [
        Ev::Stop,
        Ev::Wait(false),
        Ev::Cont,
        Ev::Look,
        Ev::Stop,
        Ev::Wait(false),
    ];
    for e in t {
        w.step(e, &t);
    }
    assert_eq!(w.model.report, None, "the second stop was reported");
}

/// NR13: the going on is heard once, whichever port gets its packet first, and the other port's packet of the same stop tells of nothing.
#[test]
fn a_going_on_is_heard_once_whichever_port_hears_it_first() {
    // the set's port heard the stop first; then the child went on, and the set's port hears that
    let mut s = Stops::default();
    assert!(s.heard_by_set(true));
    assert!(s.heard_resume());
    // the process's port gets its packet of the stop, and of the going on, late: neither records or reports anything new
    assert!(!s.heard_by_process(false));
    assert!(!s.heard_resume());
    // a stop after that is a new one
    assert!(s.heard_by_process(true));
    assert!(s.stopped());
    // and its going on, heard by the process's port, then the set's packet of the same going on
    assert!(s.heard_resume());
    assert!(!s.heard_resume());
    assert!(!s.heard_by_set(false));
}

/// NR13: a child that was killed while stopped went on to nothing: with STOPPED down and RESUMED not up, the packets are for nothing.
#[test]
fn a_stop_that_ended_with_the_child_is_not_a_going_on() {
    let mut s = Stops::default();
    assert!(s.heard_by_set(true));
    // (the caller does not call `heard_resume` without RESUMED up; the stale packets of the stop find it down)
    assert!(!s.heard_by_process(false));
    assert!(!s.heard_by_set(false));
    assert!(s.stopped());
}
