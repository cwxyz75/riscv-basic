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
            }
            Ev::Cont if self.model.stopped => {
                self.model = Model {
                    stopped: false,
                    report: Some(Report::Continued),
                };
            }
            Ev::Port if self.port => {
                self.port = false;
                self.lib.heard_by_process();
            }
            Ev::Set if self.set => {
                self.set = false;
                self.lib.heard_by_set(self.model.stopped);
            }
            Ev::Look => {
                self.lib.look(self.model.stopped);
            }
            Ev::Wait(continued) => {
                self.step(Ev::Port, trace);
                self.step(Ev::Look, trace);
                let got = self.lib.report(continued);
                let want = match self.model.report {
                    Some(Report::Stopped) => Some(Report::Stopped),
                    Some(Report::Continued) if continued => Some(Report::Continued),
                    _ => None,
                };
                if want == Some(Report::Stopped) {
                    assert_eq!(got, want, "a stop was lost: {trace:?}");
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
            }
            _ => {}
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
