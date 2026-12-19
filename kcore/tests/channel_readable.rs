//! NR8: a channel end's READABLE and PEER_CLOSED count only what a read can take now, so a reader that waited on them is never answered SHOULD_WAIT.
//!
//! The oracle is the read itself (`channel_peek`): whenever the end's **stored** word (what a waiter and a binding see) says READABLE, a read must not answer
//! SHOULD_WAIT; whenever it says PEER_CLOSED a read must not answer SHOULD_WAIT either; and a read that answers SHOULD_WAIT or PEER_CLOSED says the word's
//! opposite. After every step the audit also holds the end's count of takeable messages to a walk of its queue (`Channel::audit`) and the stored word to the
//! derived one (`obs_audit`).
//!
//! Mutations (each fails the named test): READABLE as `!queue.is_empty()` fails the first and the random test; `hold_changed_word` always false (no settle at the
//! hold) fails them through `obs_audit`; PEER_CLOSED ignoring `held_msgs` fails the closed-peer test.
//! (PEER_CLOSED stays up while a message is takeable: the reader that wakes takes it, and a draining end does not flicker.)
mod common;
use abi::signals::{PEER_CLOSED, READABLE};
use abi::status::Status;
use abi::Handle;
use common::{Rng, SEEDS};
use kcore::handle::HandleTable;
use kcore::ipc::hot;
use kcore::ipc::*;
use kcore::job::Jobs;
use kcore::observe::{Answer, View};

struct W {
    reg: kcore::ipc::KOwned,
    t: HandleTable,
    jobs: Jobs,
    a: Handle,
    b: Handle,
}

fn view<'a>(reg: &'a kcore::object::Registry<KObj>, ans: &'a mut Answer) -> View<'a, KObj> {
    ans.fit(reg.shared()).unwrap();
    View::new(reg.shared(), &reg.timers, ans)
}

impl W {
    /// A channel whose two ends have had a message each by the full path (the maps hold their floors), the observers on.
    fn new() -> W {
        let mut reg = kcore::ipc::KOwned::new();
        let mut t = HandleTable::new(kcore::handle::MAX_SLOTS);
        let mut jobs = Jobs::new();
        reg.cx().obs_enable().unwrap();
        let (a, b) =
            channel_create_in(&mut reg.cx(), &mut t, &mut Quota::uncharged(&mut jobs)).unwrap();
        for (from, to) in [(a, b), (b, a)] {
            channel_write_in(&mut reg.cx(), &mut t, from, &[0], &[], &mut jobs).unwrap();
            channel_read_in(&mut reg.cx(), &mut t, to, 8, 0, &mut jobs).unwrap();
        }
        W { reg, t, jobs, a, b }
    }

    fn write(&mut self, bytes: &[u8]) {
        channel_write_in(
            &mut self.reg.cx(),
            &mut self.t,
            self.a,
            bytes,
            &[],
            &mut self.jobs,
        )
        .unwrap();
    }

    fn word(&mut self) -> u32 {
        let end = self.t.get(self.b).unwrap().obj;
        self.reg.cx().stored_signals(end).unwrap_or(0)
    }

    fn take(&mut self) -> Result<hot::HeldRead, HotError> {
        let mut ans = Answer::new();
        let mut v = view(&self.reg.reg, &mut ans);
        hot::read_begin(&mut v, &self.t, self.b, None, (64, 0), usize::MAX)
    }

    fn abort(&mut self, held: hot::HeldRead) {
        let mut ans = Answer::new();
        let mut v = view(&self.reg.reg, &mut ans);
        held.abort(&mut v);
    }

    fn commit(&mut self, held: hot::HeldRead) {
        let mut ans = Answer::new();
        let mut v = view(&self.reg.reg, &mut ans);
        held.commit(&mut v, &mut self.jobs, &mut |_| {});
    }

    fn once(&mut self) -> Result<hot::OnceRead, HotError> {
        let mut ans = Answer::new();
        let mut v = view(&self.reg.reg, &mut ans);
        let ask = hot::OnceAsk {
            reply: None,
            max: (64, 0),
            calls_only: false,
        };
        let at = hot::once_end(&v, &self.t, self.b)?;
        let mut read = hot::OnceRead::new();
        hot::read_once(&mut v, None, at, &ask, &mut self.jobs, &mut read)?;
        Ok(read)
    }

    fn once_done(&mut self, mut read: hot::OnceRead) {
        let mut ans = Answer::new();
        let mut v = view(&self.reg.reg, &mut ans);
        read.done(&mut v, None, &mut self.jobs);
    }

    fn once_restore(&mut self, mut read: hot::OnceRead) {
        let mut ans = Answer::new();
        let mut v = view(&self.reg.reg, &mut ans);
        read.restore(&mut v, None, &mut self.jobs);
    }

    /// The oracle: the stored word agrees with what a read answers, and the audits hold.
    fn check(&mut self, what: &str) {
        let w = self.word();
        let r = channel_peek(&self.reg.reg, &self.t, self.b, None, 64, 0);
        match r {
            Ok(_) => {}
            Err(ReadError::Status(Status::ShouldWait)) => {
                assert_eq!(
                    w & READABLE,
                    0,
                    "{what}: READABLE up, a read says SHOULD_WAIT"
                );
                assert_eq!(
                    w & PEER_CLOSED,
                    0,
                    "{what}: PEER_CLOSED up, a read says SHOULD_WAIT"
                );
            }
            Err(ReadError::Status(Status::PeerClosed)) => {
                assert_ne!(
                    w & PEER_CLOSED,
                    0,
                    "{what}: a read says PEER_CLOSED, the word does not"
                );
                assert_eq!(w & READABLE, 0, "{what}");
            }
            Err(e) => panic!("{what}: {e:?}"),
        }
        if r.is_ok() {
            assert_ne!(
                w & READABLE,
                0,
                "{what}: a read takes a message, READABLE is down"
            );
        }
        self.reg.cx().obs_audit().unwrap();
        audit_bound_index(&self.reg.reg).unwrap();
    }
}

/// Two readers of one end, one message: while the first holds it READABLE is down and the second's read says SHOULD_WAIT (it is not woken for it); the put-back
/// raises READABLE.
#[test]
fn a_held_only_message_is_not_readable_and_a_put_back_makes_it_so() {
    let mut w = W::new();
    w.check("empty");
    w.write(b"one");
    assert_ne!(w.word() & READABLE, 0);
    w.check("queued");
    let held = w.take().unwrap();
    assert_eq!(w.word() & READABLE, 0, "the only message is held");
    assert_eq!(w.take().err(), Some(HotError::Status(Status::ShouldWait)));
    w.check("held");
    w.abort(held);
    assert_ne!(w.word() & READABLE, 0, "put back");
    w.check("put back");
    // a second message: READABLE stays up while one is held and one is not
    w.write(b"two");
    let held = w.take().unwrap();
    assert_ne!(w.word() & READABLE, 0, "the second is takeable");
    w.check("one held, one queued");
    let second = w.take().unwrap();
    assert_eq!(w.word() & READABLE, 0);
    w.check("both held");
    w.commit(held);
    w.check("first taken");
    w.commit(second);
    w.check("both taken");
}

/// A closed peer's end with two messages: PEER_CLOSED does not flicker while one is takeable (no rise at the first commit).
#[test]
fn peer_closed_stays_up_while_a_message_is_takeable() {
    let mut w = W::new();
    w.write(b"one");
    w.write(b"two");
    w.t.close(&mut w.reg.cx(), w.a).unwrap();
    let held = w.take().unwrap();
    assert_ne!(w.word() & PEER_CLOSED, 0, "the second is takeable");
    w.check("one held");
    let before = w.word();
    w.commit(held);
    assert_eq!(
        w.word() & !before & PEER_CLOSED,
        0,
        "no rise: it never fell"
    );
    w.check("first taken");
}

/// A closed peer's end: PEER_CLOSED is down while the only message is held and rises once, when it is taken for good (a put-back raises READABLE; nothing is held
/// then, so PEER_CLOSED is up with it).
#[test]
fn peer_closed_rises_when_the_held_message_is_taken() {
    let mut w = W::new();
    w.write(b"last");
    w.t.close(&mut w.reg.cx(), w.a).unwrap();
    assert_ne!(
        w.word() & PEER_CLOSED,
        0,
        "a closed peer's end with a queued message"
    );
    w.check("closed");
    let held = w.take().unwrap();
    assert_eq!(w.word() & (READABLE | PEER_CLOSED), 0, "held");
    w.check("held on a closed end");
    w.abort(held);
    assert_eq!(w.word() & (READABLE | PEER_CLOSED), READABLE | PEER_CLOSED);
    w.check("put back");
    let held = w.take().unwrap();
    let mut rises = 0;
    let before = w.word();
    w.commit(held);
    if w.word() & !before & PEER_CLOSED != 0 {
        rises += 1;
    }
    assert_eq!(rises, 1, "taken for good: PEER_CLOSED rises once");
    assert_eq!(w.word() & READABLE, 0);
    w.check("taken");
}

/// The one-section read (a message taken out of the queue and lent): PEER_CLOSED stays down until the copy ends, whether the peer closed before the lend or
/// while it was out, and a put-back or the end of the read raises it.
#[test]
fn a_message_out_with_a_one_section_read_holds_peer_closed_down() {
    for close_first in [true, false] {
        for restore in [true, false] {
            let mut w = W::new();
            w.write(b"m");
            if close_first {
                w.t.close(&mut w.reg.cx(), w.a).unwrap();
            }
            let read = w.once().unwrap();
            if !close_first {
                w.t.close(&mut w.reg.cx(), w.a).unwrap();
            }
            assert_eq!(
                w.word() & (READABLE | PEER_CLOSED),
                0,
                "out ({close_first})"
            );
            w.check("out");
            if restore {
                w.once_restore(read);
                assert_ne!(w.word() & READABLE, 0, "put back");
            } else {
                w.once_done(read);
                assert_eq!(w.word() & READABLE, 0);
            }
            assert_ne!(
                w.word() & PEER_CLOSED,
                0,
                "nothing out ({close_first}, {restore})"
            );
            w.check("ended");
        }
    }
}

/// Random steps over holds, put-backs, commits, one-section reads and the peer's close: the oracle holds after each.
#[test]
fn the_word_agrees_with_what_a_read_answers_after_every_step() {
    for seed in 1..=SEEDS {
        let mut rng = Rng::new(seed);
        let mut w = W::new();
        let mut held: Vec<hot::HeldRead> = Vec::new();
        let mut out: Vec<hot::OnceRead> = Vec::new();
        let mut closed = false;
        for step in 0..60 {
            match rng.below(8) {
                0 | 1 if !closed => w.write(b"msg"),
                2 => {
                    if let Ok(h) = w.take() {
                        held.push(h);
                    }
                }
                3 if !held.is_empty() => {
                    let i = rng.below(held.len() as u64) as usize;
                    let h = held.swap_remove(i);
                    w.abort(h);
                }
                4 if !held.is_empty() => {
                    let i = rng.below(held.len() as u64) as usize;
                    let h = held.swap_remove(i);
                    w.commit(h);
                }
                5 => {
                    if let Ok(r) = w.once() {
                        out.push(r);
                    }
                }
                6 if !out.is_empty() => {
                    let i = rng.below(out.len() as u64) as usize;
                    let r = out.swap_remove(i);
                    if rng.chance(50) {
                        w.once_done(r);
                    } else {
                        w.once_restore(r);
                    }
                }
                7 if !closed && rng.chance(30) => {
                    w.t.close(&mut w.reg.cx(), w.a).unwrap();
                    closed = true;
                }
                _ => {}
            }
            w.check(&format!("seed {seed} step {step}"));
        }
        for h in held.drain(..) {
            w.abort(h);
        }
        for r in out.drain(..) {
            w.once_restore(r);
        }
        w.check("end");
    }
}
