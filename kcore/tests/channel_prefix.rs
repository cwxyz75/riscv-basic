//! A read of a prefix of a queued message (D33, ABI 41.1: `channel_read` with PARTIAL): the rest of a message that is only partly read stays **in the queue**, first, as a message
//! of its own with no handles, so every holder of the end sees one state. A random run of writes (with handles), peeks, reads of a prefix with the token a peek gave, plain reads
//! and `channel_set_capacity` against a model of the queue (the bytes each message still has, its handles, the bytes it delivered): every byte is delivered once, in order; a
//! message's handles go with the first part; a token that is not the front's is BAD_STATE and changes nothing; the cost kept with the queue is the queue's sum after every step
//! (so a prefix's read gives back exactly the charge of what left); READABLE and WRITABLE agree with the model; and the kernel's own audit of the end passes.
//! Negative control: `fault-prefix-keeps-charge` (the commit of a prefix leaves the queue's cost as it was) must fail it (`make os-models`).
mod common;
use abi::channel_read_flags::token_delivered;
use abi::signals;
use abi::status::Status;
use abi::{limits, Handle};
use common::{Rng, SEEDS, STEPS};
use kcore::handle::HandleTable;
use kcore::ipc::{self, ReadError};
use std::collections::VecDeque;

/// One queued message in the model: the bytes it still has (a unique run, so a duplicate or a lost byte shows), its handles, and the bytes already delivered.
struct Msg {
    data: Vec<u8>,
    handles: usize,
    delivered: usize,
}

fn cost(m: &Msg) -> usize {
    ipc::message_cost(m.data.len(), m.handles)
}

fn run(seed: u64) {
    let mut rng = Rng::new(seed);
    let mut own = ipc::KOwned::new();
    let mut reg = own.cx();
    let mut table = HandleTable::new(4096);
    let (x, y) = ipc::channel_create(&mut reg, &mut table).unwrap();
    let mut q: VecDeque<Msg> = VecDeque::new();
    // the next byte the writer will give (so the stream of bytes is 0, 1, 2 ... mod 251: every position is told apart), and the next the reader must see
    let mut next_write = 0usize;
    let mut next_read = 0usize;
    let byte = |i: usize| (i % 251) as u8;
    for step in 0..STEPS {
        let ctx = format!("seed {seed} step {step}");
        match rng.below(10) {
            0..=2 => {
                let len = match rng.below(5) {
                    0 => 1,
                    1 => 1 + rng.below(40) as usize,
                    2 => 1 + rng.below(3000) as usize,
                    3 => limits::MAX_MSG_BYTES - rng.below(3) as usize,
                    _ => 1 + rng.below(limits::MAX_MSG_BYTES as u64) as usize,
                };
                let nh = rng.below(3) as usize;
                let data: Vec<u8> = (0..len).map(|i| byte(next_write + i)).collect();
                let hs: Vec<Handle> = (0..nh)
                    .map(|_| ipc::event_create(&mut reg, &mut table).unwrap())
                    .collect();
                let r = ipc::channel_write(&mut reg, &mut table, x, &data, &hs);
                match r {
                    Ok(()) => {
                        next_write += len;
                        q.push_back(Msg {
                            data,
                            handles: nh,
                            delivered: 0,
                        });
                    }
                    // (no room: the handles stay with the writer, nothing is queued)
                    Err(Status::ShouldWait) => {
                        for h in hs {
                            table.close(&mut reg, h).unwrap();
                        }
                    }
                    Err(e) => panic!("{ctx}: write {e:?}"),
                }
            }
            3..=7 => {
                // a read of a prefix: peek for the token, then read at most `max` bytes with it
                let peeked = ipc::channel_peek_part(&mut reg, &table, y, 64);
                let Some(front) = q.front() else {
                    assert!(peeked.is_err(), "{ctx}: peek of an empty queue");
                    continue;
                };
                let ((len, nh, token), bytes) =
                    peeked.unwrap_or_else(|e| panic!("{ctx}: peek {e:?}"));
                assert_eq!(
                    (len, nh),
                    (front.data.len(), front.handles),
                    "{ctx}: peek sizes"
                );
                assert_eq!(
                    token_delivered(token),
                    front.delivered,
                    "{ctx}: the token's delivered count"
                );
                assert_eq!(
                    &bytes[..],
                    &front.data[..bytes.len()],
                    "{ctx}: peeked bytes"
                );
                // sometimes the token is stale: another message's, or this one's before a part was read
                let stale = rng.chance(8) && front.delivered > 0;
                let used = if stale {
                    token ^ (1 << abi::channel_read_flags::DELIVERED_BITS)
                } else {
                    token
                };
                let max = match rng.below(4) {
                    0 => 1,
                    1 => 1 + rng.below(20) as usize,
                    2 => front.data.len(),
                    _ => 1 + rng.below(front.data.len() as u64 + 8) as usize,
                };
                let r = ipc::channel_read_part(&mut reg, &mut table, y, (max, 4), used);
                if stale {
                    assert!(
                        matches!(r, Err(ReadError::Status(Status::BadState))),
                        "{ctx}: a stale token is BAD_STATE, got {r:?}"
                    );
                    continue;
                }
                let got = r.unwrap_or_else(|e| panic!("{ctx}: read part {e:?}"));
                let m = q.front_mut().unwrap();
                let take = max.min(m.data.len());
                let want: Vec<u8> = m.data.drain(..take).collect();
                assert_eq!(got.data, want, "{ctx}: the bytes delivered");
                for (i, b) in got.data.iter().enumerate() {
                    assert_eq!(*b, byte(next_read + i), "{ctx}: every byte once, in order");
                }
                next_read += take;
                // the handles go with the first part, whole
                assert_eq!(
                    got.handles.len(),
                    m.handles,
                    "{ctx}: the handles of the first part"
                );
                for h in got.handles {
                    table.close(&mut reg, h).unwrap();
                }
                m.handles = 0;
                m.delivered += take;
                if m.data.is_empty() {
                    q.pop_front();
                }
            }
            8 => {
                // a plain read: of a message partly read it is the rest; too small is the sizes, nothing taken
                let max = 1 + rng.below(limits::MAX_MSG_BYTES as u64) as usize;
                let r = ipc::channel_read(&mut reg, &mut table, y, max, 4);
                match q.front() {
                    None => assert!(r.is_err(), "{ctx}"),
                    Some(m) if m.data.len() > max => assert_eq!(
                        r.err(),
                        Some(ReadError::TooSmall {
                            bytes: m.data.len(),
                            handles: m.handles
                        }),
                        "{ctx}: too small"
                    ),
                    Some(_) => {
                        let got = r.unwrap_or_else(|e| panic!("{ctx}: read {e:?}"));
                        let m = q.pop_front().unwrap();
                        assert_eq!(got.data, m.data, "{ctx}");
                        for (i, b) in got.data.iter().enumerate() {
                            assert_eq!(*b, byte(next_read + i), "{ctx}: every byte once, in order");
                        }
                        next_read += m.data.len();
                        for h in got.handles {
                            table.close(&mut reg, h).unwrap();
                        }
                    }
                }
            }
            _ => {
                // the reader lowers its capacity to the least: what is queued stays, and the figures of the end still agree
                ipc::channel_set_capacity(&mut reg, &table, y, ipc::CHANNEL_CAPACITY_MIN as u64)
                    .unwrap();
            }
        }
        let sig = |h: Handle| ipc::signals_of(&reg, &table, h).unwrap();
        assert_eq!(
            sig(y) & signals::READABLE != 0,
            !q.is_empty(),
            "{ctx}: READABLE"
        );
        if q.is_empty() {
            // (nothing queued: the peer has all the room again, whatever the prefix reads gave back on the way)
            assert!(
                ipc::signals_of(&reg, &table, x).unwrap() & signals::WRITABLE != 0,
                "{ctx}: WRITABLE"
            );
        }
        let yo = table.get(y).unwrap().obj;
        let sum: usize = q.iter().map(cost).sum();
        assert_eq!(
            ipc::channel_queued_check(&reg, yo),
            Some((sum, sum)),
            "{ctx}: the cost kept is the queue's sum, the model's"
        );
    }
    reg.obs_audit().unwrap();
}

#[test]
fn a_prefix_read_delivers_every_byte_once_in_order_and_keeps_the_rest_queued() {
    for seed in 0..SEEDS {
        run(seed);
    }
}

#[test]
fn a_prefix_read_names_its_message() {
    let mut own = ipc::KOwned::new();
    let mut reg = own.cx();
    let mut table = HandleTable::new(64);
    let (x, y) = ipc::channel_create(&mut reg, &mut table).unwrap();
    let e = ipc::event_create(&mut reg, &mut table).unwrap();
    ipc::channel_write(&mut reg, &mut table, x, b"abcdefgh", &[e]).unwrap();
    ipc::channel_write(&mut reg, &mut table, x, b"second", &[]).unwrap();
    let ((len, nh, t0), _) = ipc::channel_peek_part(&mut reg, &table, y, 0).unwrap();
    assert_eq!((len, nh, token_delivered(t0)), (8, 1, 0));
    // too few handle slots for the first part: the sizes, nothing taken
    assert_eq!(
        ipc::channel_read_part(&mut reg, &mut table, y, (3, 0), t0).err(),
        Some(ReadError::TooSmall {
            bytes: 8,
            handles: 1
        })
    );
    // no byte asked for: a prefix has at least one
    assert_eq!(
        ipc::channel_read_part(&mut reg, &mut table, y, (0, 1), t0).err(),
        Some(ReadError::TooSmall {
            bytes: 8,
            handles: 1
        })
    );
    let got = ipc::channel_read_part(&mut reg, &mut table, y, (3, 1), t0).unwrap();
    assert_eq!((&got.data[..], got.handles.len()), (&b"abc"[..], 1));
    // the rest is the front: no handles, a token that says 3 bytes went, and the old token names nothing
    let ((len, nh, t1), bytes) = ipc::channel_peek_part(&mut reg, &table, y, 16).unwrap();
    assert_eq!(
        (len, nh, token_delivered(t1), &bytes[..]),
        (5, 0, 3, &b"defgh"[..])
    );
    assert_eq!(
        ipc::channel_read_part(&mut reg, &mut table, y, (16, 0), t0).err(),
        Some(ReadError::Status(Status::BadState))
    );
    // a whole message that fits is taken whole, as a plain read does
    let got = ipc::channel_read_part(&mut reg, &mut table, y, (16, 0), t1).unwrap();
    assert_eq!(&got.data[..], b"defgh");
    let ((_, _, t2), _) = ipc::channel_peek_part(&mut reg, &table, y, 0).unwrap();
    assert_eq!(token_delivered(t2), 0);
    let got = ipc::channel_read_part(&mut reg, &mut table, y, (6, 0), t2).unwrap();
    assert_eq!(&got.data[..], b"second");
    reg.obs_audit().unwrap();
}
