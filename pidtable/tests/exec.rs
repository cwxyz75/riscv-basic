//! SGN9: an `exec` at random moments, against the table. A model holds the process that is each PID's (what `pidd` does with its handle) and
//! the one an `exec` has made and not yet committed. It is held to: **one live process per PID**, **a parent sees one end**, nothing is
//! written to a connection between `exec_prepare` and the end of the `exec`, and a signal sent is delivered to one image, once.

use pidtable::{flags, Act, Message, Pid, State, Table, INIT};
use std::collections::BTreeMap;

const KILL: u32 = 9;
const USR1: u32 = 10;
const TERM: u32 = 15;

fn bit(s: u32) -> u64 {
    1 << (s - 1)
}

struct Rng(u64);
impl Rng {
    fn next(&mut self, n: u64) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0 % n
    }
}

struct Proc {
    /// Which image is the PID's.
    image: u32,
    /// The one an `exec` has made and not committed.
    next: Option<u32>,
    /// A `USR1` sent and not yet taken by an image.
    owed: bool,
    /// Pushed to the image named and not acknowledged.
    pushed: Option<u32>,
}

#[derive(Default)]
struct Model {
    live: BTreeMap<Pid, Proc>,
    ends: BTreeMap<Pid, u32>,
    images: u32,
    delivered: u64,
    commits: u64,
}

impl Model {
    fn image(&mut self) -> u32 {
        self.images += 1;
        self.images
    }

    /// What `pidd` does with an act on the current image: a kill ends it, and with it the `exec`.
    fn act(&mut self, t: &mut Table<()>, pid: Pid, act: Act) {
        if let Act::Kill(code) = act {
            if let Some(p) = self.live.remove(&pid) {
                let _ = p;
                t.exit(pid, code, &mut |_, _| {});
            }
        }
    }

    fn held(&mut self, t: &mut Table<()>, pid: Pid) {
        while let Some(a) = t.held(pid) {
            self.act(t, pid, a);
        }
    }

    fn write(&mut self, t: &mut Table<()>) {
        while let Some((pid, m)) = t.next_message() {
            match m {
                Message::Signal(s) => {
                    assert_eq!(s, USR1, "only USR1 is blocked");
                    let p = self
                        .live
                        .get_mut(&pid)
                        .expect("a signal for a live process");
                    assert_eq!(p.next, None, "nothing is pushed during an exec");
                    assert!(p.owed, "a signal nobody sent, or one delivered before");
                    p.pushed = Some(p.image);
                }
                Message::Exited { child, .. } => {
                    assert!(!self.live.contains_key(&child), "the end of a live child");
                    let n = self.ends.entry(child).or_default();
                    *n += 1;
                    assert_eq!(*n, 1, "one end for child {child}");
                }
                _ => {}
            }
            t.written(pid, m, &mut |_, _| {});
        }
    }

    fn check(&self, t: &Table<()>, all: &[Pid], seed: u64) {
        for &pid in all {
            let running = t.info(pid).is_some_and(|i| i.state == State::Running);
            assert_eq!(
                running,
                self.live.contains_key(&pid),
                "seed {seed} pid {pid}"
            );
            if let Some(p) = self.live.get(&pid) {
                assert_eq!(
                    t.info(pid).unwrap().pending & bit(USR1) != 0,
                    p.owed,
                    "seed {seed} pid {pid}: a signal lost or made"
                );
            }
        }
    }
}

#[test]
fn exec_at_random_moments() {
    let (mut delivered, mut commits) = (0, 0);
    for seed in 1..400u64 {
        let mut rng = Rng(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1);
        let mut t = Table::new(()).unwrap();
        let mut m = Model::default();
        let parent = t.reserve(INIT, 0, ()).unwrap();
        t.bind(parent).unwrap();
        let mut all = vec![];
        for _ in 0..3 {
            let c = t.reserve(parent, 0, ()).unwrap();
            t.bind(c).unwrap();
            t.set_sets(c, 0, 0, bit(USR1)).unwrap();
            let image = m.image();
            m.live.insert(
                c,
                Proc {
                    image,
                    next: None,
                    owed: false,
                    pushed: None,
                },
            );
            all.push(c);
        }
        for _ in 0..300 {
            let pid = all[rng.next(3) as usize];
            match rng.next(9) {
                0 => {
                    if m.live.contains_key(&pid) {
                        t.exec_prepare(pid).unwrap();
                        let next = m.image();
                        let p = m.live.get_mut(&pid).unwrap();
                        p.next = Some(next);
                        // (the connection the old image was written on is not the new one's)
                    }
                }
                1 => {
                    if m.live.get(&pid).is_some_and(|p| p.next.is_some()) {
                        // (the old image's mask is the new one's)
                        t.exec_commit(pid, bit(USR1), 0).unwrap();
                        let p = m.live.get_mut(&pid).unwrap();
                        p.image = p.next.take().unwrap();
                        p.pushed = None;
                        m.commits += 1;
                        m.held(&mut t, pid);
                    } else if m.live.contains_key(&pid) {
                        assert!(t.exec_commit(pid, 0, 0).is_err(), "no exec to commit");
                    }
                }
                2 => {
                    if let Some(p) = m.live.get_mut(&pid) {
                        p.next = None;
                        t.exec_abort(pid);
                    }
                }
                3 => {
                    if m.live.contains_key(&pid) {
                        let (_, act) = t.signal(parent, pid, USR1).unwrap();
                        m.live.get_mut(&pid).unwrap().owed = true;
                        m.act(&mut t, pid, act);
                    }
                }
                4 => {
                    // (the image that was written the signal takes it, if it is still the PID's)
                    if let Some(p) = m.live.get_mut(&pid) {
                        if p.pushed == Some(p.image) {
                            p.pushed = None;
                            // (one sent again meanwhile is delivered again)
                            t.ack(pid, bit(USR1));
                            p.owed = t.info(pid).unwrap().pending & bit(USR1) != 0;
                            m.delivered += 1;
                        }
                    }
                }
                5 if rng.next(8) == 0 => {
                    let sig = if rng.next(2) == 0 { KILL } else { TERM };
                    if m.live.contains_key(&pid) {
                        let (_, act) = t.signal(parent, pid, sig).unwrap();
                        assert!(
                            matches!(act, Act::Kill(_)),
                            "the default ends it, mid-exec too"
                        );
                        // (between the kill and the end being heard of, the commit is refused)
                        assert!(t.exec_commit(pid, 0, 0).is_err(), "seed {seed}");
                        m.act(&mut t, pid, act);
                    }
                }
                _ => m.write(&mut t),
            }
            m.check(&t, &all, seed);
        }
        for &pid in &all {
            if m.live.remove(&pid).is_some() {
                t.exit(pid, 0, &mut |_, _| {});
            }
        }
        m.write(&mut t);
        for &pid in &all {
            assert_eq!(m.ends.get(&pid), Some(&1), "seed {seed}: the end of {pid}");
        }
        delivered += m.delivered;
        commits += m.commits;
    }
    assert!(delivered > 1000 && commits > 1000, "{delivered} {commits}");
}

/// What was sent during an `exec` is the new program's: at its default disposition there, and blocked as the old image's caller had it.
#[test]
fn a_signal_during_an_exec_is_the_new_images() {
    let mut t = Table::new(()).unwrap();
    let p = t.reserve(INIT, 0, ()).unwrap();
    t.bind(p).unwrap();
    let a = t.reserve(p, 0, ()).unwrap();
    t.bind(a).unwrap();
    t.set_sets(a, bit(TERM), 0, 0).unwrap();
    t.exec_prepare(a).unwrap();
    assert_eq!(
        t.raise(a, TERM),
        Act::Nothing,
        "caught by the old image: kept"
    );
    assert_eq!(t.next_message(), None);
    t.exec_commit(a, 0, 0).unwrap();
    assert_eq!(t.held(a), Some(Act::Kill(pidtable::SIGNALED_BASE - 15)));

    // (what the old image held acknowledged and blocked goes back)
    let b = t.reserve(p, 0, ()).unwrap();
    t.bind(b).unwrap();
    t.exec_prepare(b).unwrap();
    t.exec_commit(b, bit(USR1), bit(USR1)).unwrap();
    assert_eq!(t.held(b), None);
    assert_eq!(t.next_message(), Some((b, Message::Signal(USR1))));
    // (its parent cannot move it: it runs an image of its own)
    let f = t.reserve(p, flags::FORK, ()).unwrap();
    t.bind(f).unwrap();
    t.exec_prepare(f).unwrap();
    t.exec_commit(f, 0, 0).unwrap();
    assert_eq!(t.setpgid(p, f, f), Err(pidtable::Error::Access));
}

/// A connection held for want of room (`ASK`) is handed nothing while its process is in an `exec`, and the new one starts written to.
#[test]
fn a_held_connection_is_handed_nothing_during_an_exec_and_the_new_one_is_written_to() {
    let mut t = Table::new(()).unwrap();
    let p = t.reserve(INIT, 0, ()).unwrap();
    t.bind(p).unwrap();
    t.set_sets(p, bit(USR1), 0, 0).unwrap();
    while t.held(p).is_some() {}
    t.signal(INIT, p, USR1).unwrap();
    t.hold(p);
    t.exec_prepare(p).unwrap();
    assert_eq!(t.fetch(p, 0, &mut |_, _| {}), (None, 0));
    assert!(t.next_message().is_none());
    t.exec_commit(p, bit(USR1), 0).unwrap();
    assert_eq!(t.next_message(), Some((p, Message::Signal(USR1))));
}
