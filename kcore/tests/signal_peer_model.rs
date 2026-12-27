//! IPK1 (OD397): `object_signal_peer` and `object_signal` on the two ends of a channel or a socket, against a reference (the user bits of each end, and what a level,
//! a ONESHOT and an EDGE binding of each end must report). Random sets and clears from both ends, closes, binds, polls and rearms; after every step:
//!
//! * each open end's user bits (`object_signals & USER_MASK`) are the reference's, and a peer's closing changes none of them;
//! * every binding's port is READABLE exactly when the reference says the binding is ready (a level binding: a watched bit is up; ONESHOT: that and armed; EDGE: a
//!   set of a watched bit since its last report, **whether or not the bit was up**), and a poll reports what the reference says;
//! * the observer lists, the stored words and the bindings' index are consistent (`obs_audit`).
//!
//! The errors are pinned too: PEER_CLOSED with no peer, ACCESS_DENIED without the right, INVALID_ARGS for a bit outside the user bits, WRONG_TYPE for another kind.
//!
//! Mutation checks (by hand, once each): `asserted: 0` in `object_signal_peer_in`'s settle fails the EDGE rows ("a second set is a second edge"); the bits left out
//! of `signal_word` fail the first check.
mod common;
use abi::rights::Rights;
use abi::signals;
use abi::status::Status;
use abi::Handle;
use common::{Rng, SEEDS, STEPS};
use kcore::handle::HandleTable;
use kcore::ipc;
use kcore::job::Jobs;

#[derive(Clone, Copy, PartialEq, Debug)]
enum Mode {
    Level,
    Oneshot,
    Edge,
}

#[derive(Clone, Copy)]
struct Bind {
    end: usize,
    mode: Mode,
    mask: u32,
    key: u64,
    port: Handle,
    armed: bool,
    pending: u32,
}

struct World {
    reg: kcore::ipc::KOwned,
    t: HandleTable,
    h: [Handle; 2],
    open: [bool; 2],
    user: [u32; 2],
    binds: Vec<Bind>,
}

impl World {
    fn new(socket: bool) -> World {
        let mut reg = kcore::ipc::KOwned {
            reg: kcore::object::Registry::new(),
            sec: kcore::observe::Section::new(),
            col: kcore::collect::Collector::new(),
        };
        reg.cx().obs_enable().unwrap();
        let mut t = HandleTable::new(64);
        let h = if socket {
            ipc::socket_create(&mut reg.cx(), &mut t).unwrap()
        } else {
            ipc::channel_create(&mut reg.cx(), &mut t).unwrap()
        };
        World {
            reg,
            t,
            h: [h.0, h.1],
            open: [true; 2],
            user: [0; 2],
            binds: Vec::new(),
        }
    }

    fn word(&self, e: usize) -> u32 {
        ipc::signals_of(&self.reg.reg, &self.t, self.h[e]).unwrap()
    }

    fn port_readable(&self, p: Handle) -> bool {
        ipc::signals_of(&self.reg.reg, &self.t, p).unwrap() & signals::READABLE != 0
    }

    /// Is the reference's binding ready now?
    fn ready(&self, b: &Bind) -> bool {
        match b.mode {
            Mode::Level => self.user[b.end] & b.mask != 0,
            Mode::Oneshot => b.armed && self.user[b.end] & b.mask != 0,
            Mode::Edge => b.pending != 0,
        }
    }

    fn check(&mut self, why: &str) {
        for e in 0..2 {
            if self.open[e] {
                assert_eq!(
                    self.word(e) & signals::USER_MASK,
                    self.user[e],
                    "{why}: user bits of end {e}"
                );
            }
        }
        for b in &self.binds {
            assert_eq!(
                self.port_readable(b.port),
                self.ready(b),
                "{why}: binding key {} ({:?}, end {}, mask {:#x}) ready",
                b.key,
                b.mode,
                b.end,
                b.mask
            );
        }
        self.reg
            .cx()
            .obs_audit()
            .unwrap_or_else(|e| panic!("{why}: {e}"));
    }

    /// `end` clears then sets its **own** bits.
    fn signal_own(&mut self, end: usize, clear: u32, set: u32) {
        let r = ipc::object_signal(&mut self.reg.cx(), &self.t, self.h[end], clear, set);
        assert_eq!(r, Ok(()));
        self.user[end] = (self.user[end] & !clear) | set;
        self.assert_to(end, set);
    }

    /// `end` clears then sets the bits of **the other** end.
    fn signal_peer(&mut self, end: usize, clear: u32, set: u32) {
        let r = ipc::object_signal_peer(&mut self.reg.cx(), &self.t, self.h[end], clear, set);
        let peer = 1 - end;
        if !self.open[peer] {
            assert_eq!(r, Err(Status::PeerClosed));
            return;
        }
        assert_eq!(r, Ok(()));
        self.user[peer] = (self.user[peer] & !clear) | set;
        self.assert_to(peer, set);
    }

    /// The bits `set` were asserted on `end`: an armed EDGE binding of it accumulates the ones in its mask.
    fn assert_to(&mut self, end: usize, set: u32) {
        for b in &mut self.binds {
            if b.end == end && b.mode == Mode::Edge {
                b.pending |= set & b.mask;
            }
        }
    }

    fn poll(&mut self, i: usize) {
        let b = self.binds[i];
        let got = ipc::port_poll(&mut self.reg.cx(), &self.t, b.port).unwrap();
        if !self.ready(&b) {
            assert_eq!(got, None, "a poll of a binding that is not ready");
            return;
        }
        let observed = match b.mode {
            Mode::Edge => b.pending,
            _ => self.user[b.end] & b.mask,
        };
        assert_eq!(got, Some((b.key, observed)), "what the poll reported");
        match b.mode {
            Mode::Edge => self.binds[i].pending = 0,
            Mode::Oneshot => self.binds[i].armed = false,
            Mode::Level => {}
        }
    }
}

fn run(seed: u64, socket: bool) {
    let mut rng = Rng::new(seed);
    let mut w = World::new(socket);
    let mut next_key = 1;
    for step in 0..STEPS {
        let bit = |rng: &mut Rng| 1u32 << (24 + rng.below(8));
        let end = rng.below(2) as usize;
        let why = format!("seed {seed} socket {socket} step {step}");
        match rng.below(10) {
            0 | 1 if w.open[end] => {
                let (c, s) = (bit(&mut rng) | bit(&mut rng), bit(&mut rng) | bit(&mut rng));
                w.signal_peer(end, c, s);
            }
            2 if w.open[end] => {
                let b = bit(&mut rng);
                w.signal_peer(end, 0, b);
            }
            3 if w.open[end] => {
                let b = bit(&mut rng);
                w.signal_peer(end, b, 0);
            }
            4 | 5 if w.open[end] => {
                let (c, s) = (bit(&mut rng), bit(&mut rng));
                w.signal_own(end, c, s);
            }
            6 if w.open[end] && w.binds.len() < 8 => {
                let mode = [Mode::Level, Mode::Oneshot, Mode::Edge][rng.below(3) as usize];
                let mask = bit(&mut rng) | bit(&mut rng);
                let port = ipc::port_create(&mut w.reg.cx(), &mut w.t).unwrap();
                let flags = match mode {
                    Mode::Level => 0,
                    Mode::Oneshot => abi::port_flags::ONESHOT,
                    Mode::Edge => abi::port_flags::EDGE,
                };
                let key = next_key;
                next_key += 1;
                ipc::port_bind_flags_in(
                    &mut w.reg.cx(),
                    &w.t,
                    port,
                    w.h[end],
                    u64::from(mask),
                    key,
                    flags,
                    &mut Jobs::new(),
                )
                .unwrap();
                w.binds.push(Bind {
                    end,
                    mode,
                    mask,
                    key,
                    port,
                    armed: true,
                    // (an EDGE binding reports the bits of its mask that are set when it is made, once)
                    pending: if mode == Mode::Edge {
                        w.user[end] & mask
                    } else {
                        0
                    },
                });
            }
            7 | 8 if !w.binds.is_empty() => {
                let i = rng.below(w.binds.len() as u64) as usize;
                w.poll(i);
            }
            9 if !w.binds.is_empty() && rng.chance(60) => {
                let i = rng.below(w.binds.len() as u64) as usize;
                if w.binds[i].mode == Mode::Oneshot {
                    ipc::port_rearm_in(
                        &mut w.reg.cx(),
                        &w.t,
                        w.binds[i].port,
                        w.binds[i].key,
                        &mut Jobs::new(),
                    )
                    .unwrap();
                    w.binds[i].armed = true;
                }
            }
            9 if w.open[end] && rng.chance(15) => {
                // (a close: the peer keeps its bits, and a binding made through the closed handle ends)
                w.t.close(&mut w.reg.cx(), w.h[end]).unwrap();
                w.open[end] = false;
                w.binds.retain(|b| b.end != end);
            }
            _ => {}
        }
        w.check(&why);
    }
}

#[test]
fn channel_ends_against_the_reference() {
    for seed in 0..SEEDS {
        run(seed, false);
    }
}

#[test]
fn socket_ends_against_the_reference() {
    for seed in 0..SEEDS {
        run(seed, true);
    }
}

/// A bound waiter's view of "a second set is a second edge": the bit is up, the poll took the report, and the same set again is reported again.
#[test]
fn a_second_set_is_a_second_edge() {
    for socket in [false, true] {
        let mut w = World::new(socket);
        let port = ipc::port_create(&mut w.reg.cx(), &mut w.t).unwrap();
        ipc::port_bind_flags_in(
            &mut w.reg.cx(),
            &w.t,
            port,
            w.h[1],
            1 << 24,
            7,
            abi::port_flags::EDGE,
            &mut Jobs::new(),
        )
        .unwrap();
        for round in 0..3 {
            ipc::object_signal_peer(&mut w.reg.cx(), &w.t, w.h[0], 0, 1 << 24).unwrap();
            assert_eq!(
                ipc::port_poll(&mut w.reg.cx(), &w.t, port).unwrap(),
                Some((7, 1 << 24)),
                "round {round}: a set of a bit that is up is an edge"
            );
            assert_eq!(ipc::port_poll(&mut w.reg.cx(), &w.t, port).unwrap(), None);
        }
    }
}

#[test]
fn the_peers_bits_outlive_the_signaller() {
    for socket in [false, true] {
        let mut w = World::new(socket);
        ipc::object_signal_peer(&mut w.reg.cx(), &w.t, w.h[0], 0, 1 << 26).unwrap();
        w.t.close(&mut w.reg.cx(), w.h[0]).unwrap();
        let word = w.word(1);
        assert_eq!(word & signals::USER_MASK, 1 << 26, "the bit stays");
        assert_ne!(word & signals::PEER_CLOSED, 0);
        // (no peer now)
        assert_eq!(
            ipc::object_signal_peer(&mut w.reg.cx(), &w.t, w.h[1], 0, 1 << 24),
            Err(Status::PeerClosed)
        );
        // (the owner clears its own)
        ipc::object_signal(&mut w.reg.cx(), &w.t, w.h[1], 1 << 26, 0).unwrap();
        assert_eq!(w.word(1) & signals::USER_MASK, 0);
    }
}

#[test]
fn the_errors() {
    for socket in [false, true] {
        let mut w = World::new(socket);
        // a bit outside the user bits, in either mask
        for (c, s) in [(0, 1), (1, 0), (0, 1 << 23), (1 << 23, 0)] {
            assert_eq!(
                ipc::object_signal_peer(&mut w.reg.cx(), &w.t, w.h[0], c, s),
                Err(Status::InvalidArgs)
            );
            assert_eq!(
                ipc::object_signal(&mut w.reg.cx(), &w.t, w.h[0], c, s),
                Err(Status::InvalidArgs)
            );
        }
        // no SIGNAL_PEER, and no SIGNAL
        let no_peer =
            w.t.duplicate(
                &mut w.reg.cx(),
                w.h[0],
                Rights(Rights::SOCKET.0 & !Rights::SIGNAL_PEER.0 & Rights::CHANNEL.0),
            )
            .unwrap();
        assert_eq!(
            ipc::object_signal_peer(&mut w.reg.cx(), &w.t, no_peer, 0, 1 << 24),
            Err(Status::AccessDenied)
        );
        ipc::object_signal(&mut w.reg.cx(), &w.t, no_peer, 0, 1 << 24).unwrap();
        let no_own =
            w.t.duplicate(
                &mut w.reg.cx(),
                w.h[0],
                Rights(Rights::SOCKET.0 & !Rights::SIGNAL.0 & Rights::CHANNEL.0),
            )
            .unwrap();
        assert_eq!(
            ipc::object_signal(&mut w.reg.cx(), &w.t, no_own, 0, 1 << 24),
            Err(Status::AccessDenied)
        );
        ipc::object_signal_peer(&mut w.reg.cx(), &w.t, no_own, 0, 1 << 24).unwrap();
        // another kind, and nothing
        let p = ipc::port_create(&mut w.reg.cx(), &mut w.t).unwrap();
        assert_eq!(
            ipc::object_signal_peer(&mut w.reg.cx(), &w.t, p, 0, 1 << 24),
            Err(Status::WrongType)
        );
        assert_eq!(
            ipc::object_signal(&mut w.reg.cx(), &w.t, p, 0, 1 << 24),
            Err(Status::WrongType)
        );
        assert_eq!(
            ipc::object_signal_peer(&mut w.reg.cx(), &w.t, Handle(0x4444), 0, 0),
            Err(Status::BadHandle)
        );
        // an event has no peer
        let e = ipc::event_create(&mut w.reg.cx(), &mut w.t).unwrap();
        assert_eq!(
            ipc::object_signal_peer(&mut w.reg.cx(), &w.t, e, 0, 1 << 24),
            Err(Status::WrongType)
        );
    }
}

/// The user end of a channel that keeps room for the kernel's messages (a pager's or an exception channel) has the kernel's end as its peer: NOT_SUPPORTED.
#[test]
fn the_kernels_own_end_is_not_supported() {
    let mut w = World::new(false);
    ipc::channel_reserve_queue(&mut w.reg.cx(), &w.t, w.h[1], &mut Jobs::new()).unwrap();
    assert_eq!(
        ipc::object_signal_peer(&mut w.reg.cx(), &w.t, w.h[1], 0, 1 << 24),
        Err(Status::NotSupported)
    );
    // (the other direction is an ordinary end's)
    ipc::object_signal_peer(&mut w.reg.cx(), &w.t, w.h[0], 0, 1 << 24).unwrap();
}

/// K1-ORDER's other half: a bit set before `socket_shutdown` is in the peer's word when WRITE_CLOSED is (an EDGE binding of both never reports the shutdown alone).
#[test]
fn a_bit_set_before_a_shutdown_is_seen_no_later_than_write_closed() {
    let mut w = World::new(true);
    let port = ipc::port_create(&mut w.reg.cx(), &mut w.t).unwrap();
    ipc::port_bind_flags_in(
        &mut w.reg.cx(),
        &w.t,
        port,
        w.h[1],
        u64::from((1 << 24) | signals::WRITE_CLOSED),
        1,
        abi::port_flags::EDGE,
        &mut Jobs::new(),
    )
    .unwrap();
    ipc::object_signal_peer(&mut w.reg.cx(), &w.t, w.h[0], 0, 1 << 24).unwrap();
    ipc::socket_shutdown(
        &mut w.reg.cx(),
        &w.t,
        w.h[0],
        abi::socket_shutdown_how::WRITE,
    )
    .unwrap();
    let got = ipc::port_poll(&mut w.reg.cx(), &w.t, port)
        .unwrap()
        .unwrap();
    assert_eq!(got.1, (1 << 24) | signals::WRITE_CLOSED);
    assert_eq!(
        w.word(1) & ((1 << 24) | signals::WRITE_CLOSED),
        (1 << 24) | signals::WRITE_CLOSED
    );
}

/// A process's bootstrap channel's user end is marked too.
#[test]
fn a_marked_end_is_not_supported() {
    let mut w = World::new(false);
    ipc::channel_mark_kernel_peer(&mut w.reg.cx(), &w.t, w.h[1]).unwrap();
    assert_eq!(
        ipc::object_signal_peer(&mut w.reg.cx(), &w.t, w.h[1], 0, 1 << 24),
        Err(Status::NotSupported)
    );
}
