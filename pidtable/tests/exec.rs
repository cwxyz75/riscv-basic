//! SGN9: an `exec` at random moments, against the table. A model holds the process that is each PID's (what `pidd` does with its handle) and
//! the one an `exec` has made and not yet committed. It is held to: **one live process per PID**, **a parent sees one end**, nothing is
//! written to a connection between `exec_prepare` and the end of the `exec`, and a signal sent is delivered to one image, once.

use pidtable::{flags, Act, ChildState, Message, Pid, State, Table, INIT};
use std::collections::{BTreeMap, VecDeque};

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

// ---- the children over an `exec`: the server is the truth about them ----

/// What an image knows of a child, as the C library keeps it: from `posix_spawn`, from the list it asked for, or from what was pushed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Seen {
    /// Started (or listed), not known to have ended or stopped.
    Running,
    Stopped {
        told: bool,
    },
    Continued,
    Ended(i32),
}

/// What a child is in the image's table: what it knows, and the last stop or going on it has heard of.
#[derive(Debug, Clone, Copy)]
struct Kept {
    seen: Seen,
    turn: u32,
}

/// What is in the image's connection, written and not read: the message, and the child's `turn` as it was written.
type Wire = VecDeque<(Message, u32)>;

struct Parent {
    pid: Pid,
    /// The image's table of children: `None` from a commit until the list is had (nothing is read meanwhile).
    view: Option<BTreeMap<Pid, Kept>>,
    wire: Wire,
}

impl Parent {
    /// `pidd` writes what it owes to whoever is next: the parent's goes into its connection.
    fn write(&mut self, t: &mut Table<()>) {
        if let Some((to, m)) = t.next_message() {
            let turn = match m {
                Message::Stopped { turn, .. } | Message::Continued { turn, .. } => turn,
                _ => 0,
            };
            if to == self.pid {
                self.wire.push_back((m, turn));
            }
            t.written(to, m, &mut |_, _| {});
        }
    }

    /// The image reads one, as `spawn.rs` does.
    fn read(&mut self, waited: &[Pid], seed: u64) {
        let Some(view) = self.view.as_mut() else {
            return;
        };
        let Some((m, turn)) = self.wire.pop_front() else {
            return;
        };
        match m {
            Message::Exited {
                child,
                code,
                released,
            } => {
                if released {
                    view.remove(&child);
                } else if let Some(v) = view.get_mut(&child) {
                    v.seen = Seen::Ended(code);
                } else {
                    // (listed as ended, and waited for, before this was read)
                    assert!(
                        waited.contains(&child),
                        "seed {seed}: the end of child {child}, which the image does not know"
                    );
                }
            }
            // (only a newer stop or going on changes anything: the list may have been ahead of what was written)
            Message::Stopped { child, .. } | Message::Continued { child, .. } => {
                let Some(v) = view.get_mut(&child) else {
                    return;
                };
                if turn <= v.turn || matches!(v.seen, Seen::Ended(_)) {
                    return;
                }
                v.turn = turn;
                v.seen = if matches!(m, Message::Stopped { .. }) {
                    Seen::Stopped { told: false }
                } else {
                    // (also one whose stop was never heard: of a stop and a going on only the later is written)
                    Seen::Continued
                };
            }
            // (one cancelled before the list was made is not on it)
            Message::Gone { child } => {
                view.remove(&child);
            }
            _ => {}
        }
    }

    fn state(state: ChildState) -> Seen {
        match state {
            ChildState::Reserved | ChildState::Running => Seen::Running,
            ChildState::Stopped { told, .. } => Seen::Stopped { told },
            ChildState::Continued => Seen::Continued,
            ChildState::Ended(code) => Seen::Ended(code),
        }
    }

    /// The new image asks for its children, `page` at a time.
    fn list(&mut self, t: &mut Table<()>, page: usize) {
        let mut view = BTreeMap::new();
        let (mut cursor, mut calls) = (0, 0);
        loop {
            cursor = t.children_page(self.pid, cursor, page, &mut |c| {
                let kept = Kept {
                    seen: Self::state(c.state),
                    turn: c.turn,
                };
                view.insert(c.pid, kept);
            });
            calls += 1;
            assert!(calls < 100, "the walk ends");
            if cursor == 0 {
                break;
            }
        }
        self.view = Some(view);
    }
}

#[test]
fn children_over_exec_at_random_moments() {
    let (mut execs, mut waits, mut gone, mut vfork_ends) = (0, 0, 0, 0);
    for seed in 1..3000u64 {
        let mut rng = Rng(seed.wrapping_mul(0x2545_F491_4F6C_DD1D) | 1);
        let mut t: Table<()> = Table::new(()).unwrap();
        let shell = t.reserve(INIT, 0, ()).unwrap();
        t.bind(shell).unwrap();
        let pid = t.reserve(shell, 0, ()).unwrap();
        t.bind(pid).unwrap();
        let ignores = rng.next(5) == 0;
        if ignores {
            t.set_sets(pid, 0, bit(17), 0).unwrap();
        }
        let mut p = Parent {
            pid,
            view: Some(BTreeMap::new()),
            wire: Wire::new(),
        };
        // the children made, those still reserved, and those a wait has answered for
        let (mut made, mut reserved, mut waited) = (vec![], vec![], vec![]);
        let mut execing = false;
        // (the reservations the image running made itself: its start's failure is the only end of one it hears of by itself)
        let mut mine = vec![];
        for _step in 0..80 {
            let any = |rng: &mut Rng, v: &[Pid]| {
                (!v.is_empty()).then(|| v[rng.next(v.len() as u64) as usize])
            };
            match rng.next(13) {
                // a start (another thread's `posix_spawn`): the reservation first
                0 => {
                    if let Some(view) = p.view.as_mut() {
                        let c = t.reserve(pid, 0, ()).unwrap();
                        view.insert(
                            c,
                            Kept {
                                seen: Seen::Running,
                                turn: 0,
                            },
                        );
                        made.push(c);
                        reserved.push(c);
                        mine.push(c);
                    }
                }
                // the launcher binds it, gives up, or it was a `vfork` child that ended
                1..=3 => {
                    if let Some(c) = any(&mut rng, &reserved) {
                        reserved.retain(|&x| x != c);
                        match rng.next(3) {
                            0 => {
                                t.cancel(c, &mut |_, _| {});
                                gone += 1;
                                // (an image that reserved it itself forgets it itself)
                                if let Some(view) = p.view.as_mut().filter(|_| mine.contains(&c)) {
                                    view.remove(&c);
                                }
                            }
                            1 if p.view.is_some() && !execing => {
                                assert!(t.end_reserved(pid, c, 127 << 8));
                                vfork_ends += 1;
                                let view = p.view.as_mut().unwrap();
                                if ignores {
                                    view.remove(&c);
                                    assert!(t.reap(pid, c, &mut |_, _| {}));
                                } else {
                                    view.insert(
                                        c,
                                        Kept {
                                            seen: Seen::Ended(127 << 8),
                                            turn: 0,
                                        },
                                    );
                                }
                            }
                            _ => t.bind(c).unwrap(),
                        }
                    }
                }
                4 => {
                    if let Some(c) = any(&mut rng, &made) {
                        t.exit(c, 7, &mut |_, _| {});
                    }
                }
                5 => {
                    if let Some(c) = any(&mut rng, &made) {
                        let stop = !t.is_stopped(c);
                        t.stopped(c, stop);
                    }
                }
                // a wait takes what the image knows
                6 | 7 => {
                    let Some(view) = p.view.as_mut() else {
                        continue;
                    };
                    let found = view.iter().find_map(|(&c, &k)| match k.seen {
                        Seen::Ended(_) | Seen::Stopped { told: false } | Seen::Continued => {
                            Some((c, k))
                        }
                        _ => None,
                    });
                    let Some((c, k)) = found else {
                        continue;
                    };
                    match k.seen {
                        Seen::Ended(_) => {
                            assert!(
                                !waited.contains(&c),
                                "seed {seed}: child {c} waited for twice"
                            );
                            waited.push(c);
                            view.remove(&c);
                            made.retain(|&x| x != c);
                            t.reap(pid, c, &mut |_, _| {});
                            waits += 1;
                        }
                        seen => {
                            let after = match seen {
                                Seen::Continued => Seen::Running,
                                _ => Seen::Stopped { told: true },
                            };
                            view.insert(c, Kept { seen: after, ..k });
                            t.took(pid, c, k.turn);
                        }
                    }
                }
                8 => {
                    if !execing && p.view.is_some() {
                        t.exec_prepare(pid).unwrap();
                        execing = true;
                    }
                }
                9 => {
                    if execing {
                        if rng.next(4) == 0 {
                            t.exec_abort(pid);
                        } else {
                            t.exec_commit(pid, 0, 0).unwrap();
                            (p.view, p.wire) = (None, Wire::new());
                            mine.clear();
                            execs += 1;
                        }
                        execing = false;
                    }
                }
                10 => {
                    if p.view.is_none() {
                        p.list(&mut t, 1 + rng.next(3) as usize);
                    }
                }
                11 => p.write(&mut t),
                _ => p.read(&waited, seed),
            }
        }
        // what is in flight comes to its end, and the image reads all
        if execing {
            t.exec_commit(pid, 0, 0).unwrap();
            (p.view, p.wire) = (None, Wire::new());
            mine.clear();
        }
        if p.view.is_none() {
            p.list(&mut t, 2);
        }
        for c in reserved.drain(..) {
            t.cancel(c, &mut |_, _| {});
            if mine.contains(&c) {
                p.view.as_mut().unwrap().remove(&c);
            }
        }
        let mut turns = 0;
        while t.owed() || !p.wire.is_empty() {
            p.write(&mut t);
            p.read(&waited, seed);
            turns += 1;
            assert!(turns < 1000);
        }
        // every child the server holds is known to the image, as it is; and no other is
        t.exec_prepare(pid).unwrap();
        t.exec_commit(pid, 0, 0).unwrap();
        let mut held = BTreeMap::new();
        let mut cursor = 0;
        loop {
            cursor = t.children_page(pid, cursor, 64, &mut |c| {
                held.insert(c.pid, c.state);
            });
            if cursor == 0 {
                break;
            }
        }
        let view = p.view.take().unwrap();
        for (c, s) in &held {
            let seen = view
                .get(c)
                .unwrap_or_else(|| panic!("seed {seed}: child {c} ({s:?}) unknown to its parent"));
            assert_ne!(
                *s,
                ChildState::Reserved,
                "seed {seed}: child {c} still reserved"
            );
            // (a going on whose stop was never heard is written and changes nothing: Linux's `SIGCHLD` is all there is to it)
            assert_eq!(seen.seen, Parent::state(*s), "seed {seed} child {c}");
        }
        for c in view.keys() {
            assert!(held.contains_key(c), "seed {seed}: a phantom child {c}");
        }
    }
    assert!(
        execs > 500 && waits > 500 && gone > 500 && vfork_ends > 100,
        "{execs} {waits} {gone} {vfork_ends}"
    );
}

// ---- a refused `ACK`, `REAP` or ask during an `exec`: the table's side only ----
// The C library gives such an `exec` up (`ENOMEM`), because of what these show. No test here makes a refusal or runs the library.

/// A running parent and, of it, a running process that blocks `USR1`.
fn parent_and_one() -> (Table<()>, Pid, Pid) {
    let mut t = Table::new(()).unwrap();
    let parent = t.reserve(INIT, 0, ()).unwrap();
    t.bind(parent).unwrap();
    let c = t.reserve(parent, 0, ()).unwrap();
    t.bind(c).unwrap();
    t.set_sets(c, 0, 0, bit(USR1)).unwrap();
    (t, parent, c)
}

/// Write everything owed, and say what was written to `to`.
fn written_to(t: &mut Table<()>, to: Pid) -> Vec<Message> {
    let mut out = Vec::new();
    for _ in 0..64 {
        let Some((pid, m)) = t.next_message() else {
            return out;
        };
        t.written(pid, m, &mut |_, _| {});
        if pid == to {
            out.push(m);
        }
    }
    panic!("the writing ends");
}

fn listed(t: &mut Table<()>, parent: Pid) -> Vec<(Pid, ChildState)> {
    let mut out = Vec::new();
    let next = t.children_page(parent, 0, 8, &mut |c| out.push((c.pid, c.state)));
    assert_eq!(next, 0);
    out
}

#[test]
fn a_signal_whose_ack_was_refused_stays_with_the_image_that_took_it() {
    let (mut t, _, c) = parent_and_one();
    t.raise(c, USR1);
    assert_eq!(written_to(&mut t, c), [Message::Signal(USR1)]);
    // the `ACK` is refused: the `exec` is given up, and nothing is written again to the image that has the signal
    t.exec_prepare(c).unwrap();
    t.exec_abort(c);
    assert_eq!(written_to(&mut t, c), []);
    assert_ne!(t.info(c).unwrap().pending & bit(USR1), 0);
    // told then, the next `exec` has nothing of it to deliver a second time
    t.ack(c, bit(USR1));
    t.exec_prepare(c).unwrap();
    t.exec_commit(c, bit(USR1), 0).unwrap();
    assert_eq!(written_to(&mut t, c), []);
    assert_eq!(t.info(c).unwrap().pending, 0);
    // (a commit with the `ACK` still owed would have: which is why there is none)
    t.raise(c, USR1);
    assert_eq!(written_to(&mut t, c), [Message::Signal(USR1)]);
    t.exec_prepare(c).unwrap();
    t.exec_commit(c, bit(USR1), 0).unwrap();
    assert_eq!(written_to(&mut t, c), [Message::Signal(USR1)]);
}

#[test]
fn a_child_that_ends_during_a_failed_exec_is_told_to_the_old_image_once() {
    let (mut t, parent, c) = parent_and_one();
    t.exec_prepare(parent).unwrap();
    t.exit(c, 7, &mut |_, _| {});
    assert_eq!(written_to(&mut t, parent), []);
    t.exec_abort(parent);
    assert_eq!(written_to(&mut t, parent).len(), 1);
    assert_eq!(written_to(&mut t, parent), []);
    assert!(t.reap(parent, c, &mut |_, _| {}));
    assert!(!t.reap(parent, c, &mut |_, _| {}));
}

#[test]
fn a_child_not_yet_reaped_is_listed_to_the_next_image_and_once_reaped_to_none() {
    let (mut t, parent, c) = parent_and_one();
    t.exit(c, 7, &mut |_, _| {});
    assert_eq!(written_to(&mut t, parent).len(), 1);
    // waited for, and the `REAP` refused: the `exec` is given up, for a later image would be given the child again
    t.exec_prepare(parent).unwrap();
    t.exec_abort(parent);
    assert_eq!(written_to(&mut t, parent), []);
    t.exec_prepare(parent).unwrap();
    t.exec_commit(parent, 0, 0).unwrap();
    assert_eq!(listed(&mut t, parent), [(c, ChildState::Ended(7))]);
    // told, it is gone for every image after
    assert!(t.reap(parent, c, &mut |_, _| {}));
    t.exec_prepare(parent).unwrap();
    t.exec_commit(parent, 0, 0).unwrap();
    assert_eq!(listed(&mut t, parent), []);
}

#[test]
fn what_a_refused_ask_left_held_comes_once_after_a_failed_exec_or_a_committed_one() {
    for commit in [false, true] {
        let (mut t, _, c) = parent_and_one();
        t.raise(c, USR1);
        // (no room to write it: held, to be asked for, and the asking refused)
        t.hold(c);
        t.exec_prepare(c).unwrap();
        assert_eq!(t.fetch(c, 0, &mut |_, _| {}), (None, 0));
        assert_eq!(written_to(&mut t, c), []);
        if commit {
            t.exec_commit(c, bit(USR1), 0).unwrap();
            // the new connection was refused nothing: it is written
            assert_eq!(written_to(&mut t, c), [Message::Signal(USR1)]);
            assert_eq!(t.fetch(c, 0, &mut |_, _| {}), (None, 0));
        } else {
            t.exec_abort(c);
            assert_eq!(written_to(&mut t, c), [Message::Ask]);
            let got = t.fetch(c, 0, &mut |_, _| {});
            assert_eq!(got, (Some(Message::Signal(USR1)), 1));
            assert_eq!(t.fetch(c, 1, &mut |_, _| {}), (None, 1));
            assert_eq!(written_to(&mut t, c), []);
        }
    }
}
