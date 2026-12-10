//! WRITABLE on a channel (OF3, OD266 D3): an end is WRITABLE exactly while its peer's queue has room for a message of the maximum size (65,536 bytes) and a free
//! slot, and a write of the maximum size succeeds exactly then (so the signal and the write agree). A random run of writes and reads of every size against a
//! model of the peer's queue (count and bytes); the signal is checked after every step on both ends, and a maximum-size write is attempted whenever WRITABLE is up.
//! Negative control: `fault-writable-some-room` (the rule before OF3, room for some message) must fail it (`make os-models`).
mod common;
use abi::signals;
use abi::status::Status;
use abi::{limits, Handle};
use common::{Rng, SEEDS, STEPS};
use kcore::handle::HandleTable;
use kcore::ipc::{self};

fn run(seed: u64) {
    let mut rng = Rng::new(seed);
    let mut own_reg = kcore::ipc::KOwned::new();
    let mut reg = own_reg.cx();
    let mut table = HandleTable::new(64);
    let (x, y) = ipc::channel_create(&mut reg, &mut table).unwrap();
    // model of the queue y reads (what x writes)
    let mut q: Vec<usize> = Vec::new();
    let buf = vec![7u8; limits::MAX_MSG_BYTES];
    let room = |q: &Vec<usize>, len: usize| {
        q.len() < limits::MAX_QUEUED_MSGS
            && q.iter().sum::<usize>() + len <= limits::MAX_QUEUED_BYTES
    };
    for step in 0..STEPS {
        let ctx = format!("seed {seed} step {step}");
        match rng.below(10) {
            0..=4 => {
                let len = match rng.below(6) {
                    0 => 0,
                    1 => 1 + rng.below(64) as usize,
                    2 => limits::MAX_MSG_BYTES,
                    3 => limits::MAX_MSG_BYTES - rng.below(8) as usize,
                    _ => rng.below(limits::MAX_MSG_BYTES as u64 + 1) as usize,
                };
                let r = ipc::channel_write(&mut reg, &mut table, x, &buf[..len], &[]);
                if room(&q, len) {
                    assert_eq!(r, Ok(()), "{ctx}: a write of {len} with room");
                    q.push(len);
                } else {
                    assert_eq!(
                        r,
                        Err(Status::ShouldWait),
                        "{ctx}: a write of {len} without room"
                    );
                }
            }
            5..=8 => {
                let r = ipc::channel_read(&mut reg, &mut table, y, limits::MAX_MSG_BYTES, 4);
                if q.is_empty() {
                    assert!(r.is_err(), "{ctx}: read of an empty queue");
                } else {
                    let m = r.unwrap_or_else(|e| panic!("{ctx}: read {e:?}"));
                    assert_eq!(m.data.len(), q.remove(0), "{ctx}");
                }
            }
            _ => {
                // drain a lot, so the queue passes the threshold again and again
                while !q.is_empty() && rng.chance(80) {
                    ipc::channel_read(&mut reg, &mut table, y, limits::MAX_MSG_BYTES, 4).unwrap();
                    q.remove(0);
                }
            }
        }
        let sig = |h: Handle| ipc::signals_of(&reg, &table, h).unwrap();
        // x's WRITABLE reflects y's queue; y's reflects x's (empty)
        assert_eq!(
            sig(x) & signals::WRITABLE != 0,
            room(&q, limits::MAX_MSG_BYTES),
            "{ctx}: WRITABLE with {} messages queued, {} bytes",
            q.len(),
            q.iter().sum::<usize>()
        );
        assert_eq!(
            sig(y) & signals::WRITABLE,
            signals::WRITABLE,
            "{ctx}: y's peer queue is empty"
        );
        assert_eq!(
            sig(y) & signals::READABLE != 0,
            !q.is_empty(),
            "{ctx}: READABLE"
        );
        // (KSC4: the bytes kept with y's queue are the queue's sum, which is the model's)
        let yo = table.get(y).unwrap().obj;
        assert_eq!(
            ipc::channel_queued_check(&reg, yo),
            Some((q.iter().sum::<usize>(), q.iter().sum::<usize>())),
            "{ctx}: the queued bytes kept are the sum"
        );
    }
}

#[test]
fn writable_is_room_for_a_maximum_message() {
    for seed in 0..SEEDS {
        run(seed);
    }
}

/// The edges: the queue at 192 KiB plus one byte of the budget left is not WRITABLE, one maximum message fits at 192 KiB exactly, and 128 queued
/// messages are not WRITABLE however small.
#[test]
fn the_threshold_edges() {
    let mut own_reg = kcore::ipc::KOwned::new();
    let mut reg = own_reg.cx();
    let mut table = HandleTable::new(64);
    let (x, _y) = ipc::channel_create(&mut reg, &mut table).unwrap();
    let w = |reg: &kcore::object::Registry<kcore::ipc::KObj>, table: &HandleTable| {
        ipc::signals_of(reg, table, x).unwrap() & signals::WRITABLE != 0
    };
    let big = vec![0u8; limits::MAX_MSG_BYTES];
    assert!(w(&reg, &table));
    for _ in 0..3 {
        ipc::channel_write(&mut reg, &mut table, x, &big, &[]).unwrap();
    }
    // 3 * 64 KiB queued, 64 KiB left: a maximum message fits exactly
    assert!(w(&reg, &table));
    ipc::channel_write(&mut reg, &mut table, x, &[0], &[]).unwrap();
    // one byte more queued: no room for a maximum message, yet a small one still writes
    assert!(!w(&reg, &table));
    ipc::channel_write(&mut reg, &mut table, x, &[0], &[]).unwrap();
    assert_eq!(
        ipc::channel_write(&mut reg, &mut table, x, &big, &[]),
        Err(Status::ShouldWait)
    );

    let (x, _y) = ipc::channel_create(&mut reg, &mut table).unwrap();
    for i in 0..limits::MAX_QUEUED_MSGS {
        assert!(
            ipc::signals_of(&reg, &table, x).unwrap() & signals::WRITABLE != 0,
            "message {i}"
        );
        ipc::channel_write(&mut reg, &mut table, x, &[], &[]).unwrap();
    }
    assert!(ipc::signals_of(&reg, &table, x).unwrap() & signals::WRITABLE == 0);
}
