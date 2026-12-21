//! SIO2: the pipelined client (`svc::pipeline`) against a fake back end over in-memory channels.

use std::cell::RefCell;
use std::collections::VecDeque;
use std::rc::Rc;

use falloc::{FVec, NoMemory};
use svc::pipeline::{Event, Link, Pipeline, Recv, Refused, SendError};

fn fv<T: Clone>(xs: &[T]) -> FVec<T> {
    FVec::try_from_slice(xs).unwrap()
}

type Msg = (Vec<u8>, Vec<u64>);

/// Both directions of one channel, and the back end's end of it.
#[derive(Default)]
struct Wire {
    requests: VecDeque<Vec<u8>>,
    replies: VecDeque<Msg>,
    /// The back end has gone: what it queued is still read, then the channel says closed.
    dead: bool,
    /// Writes are refused with this status (no room).
    refuse: Option<i32>,
    closed_handles: Vec<u64>,
}

#[derive(Clone, Default)]
struct Chan(Rc<RefCell<Wire>>);

impl Chan {
    /// The back end takes every request: `(txid, payload)`.
    fn take_requests(&self) -> Vec<(u32, Vec<u8>)> {
        let mut w = self.0.borrow_mut();
        w.requests
            .drain(..)
            .map(|m| {
                let t = u32::from_le_bytes([m[0], m[1], m[2], m[3]]);
                (t, m[4..].to_vec())
            })
            .collect()
    }

    fn reply(&self, txid: u32, body: &[u8]) {
        self.reply_with(txid, body, vec![]);
    }

    fn reply_with(&self, txid: u32, body: &[u8], handles: Vec<u64>) {
        let mut m = txid.to_le_bytes().to_vec();
        m.extend_from_slice(body);
        self.0.borrow_mut().replies.push_back((m, handles));
    }

    fn die(&self) {
        self.0.borrow_mut().dead = true;
    }
}

impl Link for Chan {
    fn send(&mut self, msg: &[u8]) -> Result<(), SendError> {
        let mut w = self.0.borrow_mut();
        if w.dead {
            return Err(SendError::Closed);
        }
        if let Some(s) = w.refuse {
            return Err(SendError::Refused(s));
        }
        w.requests.push_back(msg.to_vec());
        Ok(())
    }

    fn recv(&mut self) -> Recv {
        let mut w = self.0.borrow_mut();
        match w.replies.pop_front() {
            Some((b, h)) => Recv::Msg(fv(&b), fv(&h)),
            None if w.dead => Recv::Closed,
            None => Recv::Empty,
        }
    }

    fn close(&mut self, handle: u64) {
        self.0.borrow_mut().closed_handles.push(handle);
    }
}

/// A request whose payload is `tag`, under the id the pipeline gives.
fn request(tag: u32) -> impl FnOnce(u32) -> Result<FVec<u8>, NoMemory> {
    move |txid| FVec::try_from_slice(&[txid.to_le_bytes(), tag.to_le_bytes()].concat())
}

fn submit(p: &mut Pipeline<u32>, c: &mut Chan, tag: u32) {
    p.submit(c, tag, request(tag)).expect("room");
}

fn drain(p: &mut Pipeline<u32>, c: &mut Chan) -> Vec<Event<u32>> {
    let mut v = Vec::new();
    while let Some(e) = p.next(c) {
        v.push(e);
    }
    v
}

#[test]
fn thirty_two_outstanding_answered_out_of_order_reach_their_own_continuations() {
    let mut c = Chan::default();
    let mut p = Pipeline::new(32);
    for tag in 0..32 {
        submit(&mut p, &mut c, tag);
    }
    assert_eq!(p.outstanding(), 32);
    let mut reqs = c.take_requests();
    assert!(reqs.iter().all(|(t, _)| t & 0x8000_0000 == 0));
    // a scrambled order (7 is coprime to 32, so every index once)
    let order: Vec<usize> = (0..32).map(|i| (i * 7 + 3) % 32).collect();
    reqs = order.iter().map(|&i| reqs[i].clone()).collect();
    for (txid, payload) in &reqs {
        c.reply(*txid, payload);
    }
    let got = drain(&mut p, &mut c);
    assert_eq!(got.len(), 32);
    for (e, (_, payload)) in got.iter().zip(&reqs) {
        let Event::Reply { token, bytes, .. } = e else {
            panic!("{e:?}");
        };
        assert_eq!(token.to_le_bytes().to_vec(), *payload);
        assert_eq!(&bytes[4..], &payload[..], "the token's own reply");
    }
    assert_eq!(p.outstanding(), 0);
    assert!(!p.is_dead());
}

#[test]
fn a_back_end_that_dies_fails_every_outstanding_request() {
    let mut c = Chan::default();
    let mut p = Pipeline::new(32);
    for tag in 0..32 {
        submit(&mut p, &mut c, tag);
    }
    let reqs = c.take_requests();
    // one reply was queued before it died: it is still delivered
    c.reply(reqs[5].0, b"ok");
    c.die();
    let got = drain(&mut p, &mut c);
    assert!(matches!(got[0], Event::Reply { token: 5, .. }));
    let mut failed: Vec<u32> = got[1..]
        .iter()
        .map(|e| match e {
            Event::Unavailable { token } => *token,
            e => panic!("{e:?}"),
        })
        .collect();
    failed.sort_unstable();
    assert_eq!(failed, (0..32).filter(|&t| t != 5).collect::<Vec<_>>());
    assert!(p.is_dead());
    assert_eq!(p.outstanding(), 0);
    assert_eq!(
        p.submit(&mut c, 99, request(99)),
        Err((Refused::Unavailable, 99))
    );
    assert_eq!(p.next(&mut c), None);
}

#[test]
fn the_limit_refuses_at_once_and_a_reply_makes_room() {
    let mut c = Chan::default();
    let mut p = Pipeline::new(2);
    submit(&mut p, &mut c, 1);
    submit(&mut p, &mut c, 2);
    assert_eq!(p.submit(&mut c, 3, request(3)), Err((Refused::Full, 3)));
    assert_eq!(c.0.borrow().requests.len(), 2, "nothing was sent");
    let reqs = c.take_requests();
    c.reply(reqs[1].0, b"");
    assert_eq!(drain(&mut p, &mut c).len(), 1);
    submit(&mut p, &mut c, 3);
}

#[test]
fn a_send_the_channel_refuses_leaves_nothing_outstanding() {
    let mut c = Chan::default();
    let mut p = Pipeline::new(4);
    c.0.borrow_mut().refuse = Some(-5);
    assert_eq!(p.submit(&mut c, 1, request(1)), Err((Refused::Send(-5), 1)));
    assert_eq!(p.outstanding(), 0);
    c.0.borrow_mut().refuse = None;
    submit(&mut p, &mut c, 2);
    // a send to a closed channel is refused; the replies queued before the close are still delivered
    let reqs = c.take_requests();
    c.reply(reqs[0].0, b"");
    c.die();
    assert_eq!(
        p.submit(&mut c, 3, request(3)),
        Err((Refused::Unavailable, 3))
    );
    assert!(matches!(
        p.next(&mut c),
        Some(Event::Reply { token: 2, .. })
    ));
}

#[test]
fn replies_nobody_asked_for_are_dropped_and_their_handles_closed() {
    let mut c = Chan::default();
    let mut p = Pipeline::new(4);
    submit(&mut p, &mut c, 1);
    let (txid, _) = c.take_requests()[0];
    c.reply_with(txid | 0x8000_0000, b"a kernel-stamped id", vec![7]);
    c.reply_with(txid.wrapping_add(100), b"unknown", vec![8, 9]);
    c.0.borrow_mut().replies.push_back((vec![1, 2], vec![10]));
    c.reply_with(txid, b"mine", vec![11]);
    c.reply_with(txid, b"twice", vec![12]);
    let got = drain(&mut p, &mut c);
    assert_eq!(
        got,
        vec![Event::Reply {
            token: 1,
            bytes: fv(&[&txid.to_le_bytes()[..], b"mine"].concat()),
            handles: fv(&[11]),
        }]
    );
    assert_eq!(c.0.borrow().closed_handles, vec![7, 8, 9, 10, 12]);
}

#[test]
fn a_flood_of_strays_does_not_hold_the_loop() {
    let mut c = Chan::default();
    let mut p: Pipeline<u32> = Pipeline::new(4);
    for _ in 0..100 {
        c.reply(12345, b"noise");
    }
    assert_eq!(p.next(&mut c), None);
    assert!(
        !c.0.borrow().replies.is_empty(),
        "one call drops a bounded number and returns"
    );
}

#[test]
fn ids_keep_bit_31_clear_and_skip_the_outstanding_ones_at_the_wrap() {
    let mut c = Chan::default();
    let mut p = Pipeline::new(4);
    submit(&mut p, &mut c, 0); // id 1 stays outstanding across the wrap
    p.set_last_id(0x7fff_fffe);
    for tag in 1..4 {
        submit(&mut p, &mut c, tag);
    }
    let ids: Vec<u32> = c.take_requests().iter().map(|r| r.0).collect();
    assert_eq!(ids, vec![1, 0x7fff_ffff, 2, 3]);
}

#[test]
fn a_call_takes_an_id_of_the_same_sequence_and_none_once_dead() {
    let mut c = Chan::default();
    let mut p = Pipeline::new(1);
    submit(&mut p, &mut c, 1); // id 1 is outstanding, and the limit is reached
    p.set_last_id(0x7fff_ffff);
    assert_eq!(
        p.call_id(),
        Ok(2),
        "not the outstanding one; the limit is no bar"
    );
    assert_eq!(p.call_id(), Ok(3));
    assert_eq!(p.outstanding(), 1);
    c.die();
    drain(&mut p, &mut c);
    assert_eq!(p.call_id(), Err(Refused::Unavailable));
}

/// A link whose next read finds a reply it could not hold (no memory).
struct Lossy(Chan, Option<u32>);

impl Link for Lossy {
    fn send(&mut self, msg: &[u8]) -> Result<(), SendError> {
        self.0.send(msg)
    }
    fn recv(&mut self) -> Recv {
        match self.1.take() {
            Some(id) => Recv::Lost(id),
            None => self.0.recv(),
        }
    }
    fn close(&mut self, h: u64) {
        self.0.close(h)
    }
}

#[test]
fn a_reply_that_could_not_be_held_fails_only_its_request() {
    let mut c = Chan::default();
    let mut p = Pipeline::new(8);
    submit(&mut p, &mut c, 1);
    submit(&mut p, &mut c, 2);
    let reqs = c.take_requests();
    let (lost_id, kept_id) = (reqs[0].0, reqs[1].0);
    c.reply(kept_id, b"ok");
    let mut l = Lossy(c, Some(lost_id));
    let mut got = Vec::new();
    while let Some(e) = p.next(&mut l) {
        got.push(e);
    }
    assert!(matches!(got[0], Event::Unavailable { token: 1 }), "{got:?}");
    assert!(matches!(got[1], Event::Reply { token: 2, .. }), "{got:?}");
    assert!(!p.is_dead(), "the back end goes on");
    assert_eq!(p.outstanding(), 0);
}
