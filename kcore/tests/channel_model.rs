//! WRITABLE on a channel (OF3, OD266 D3, KLIM6): an end is WRITABLE exactly while its peer's queue has room, under the queue's capacity, for `CHANNEL_CAPACITY_MIN` of
//! cost (KLIM14: a maximum message, 65,536 bytes and 253 handles, with the overhead; the capacity is never below it), and a write of that size succeeds then (so
//! the signal and the write agree). A random run of writes, reads and `channel_set_capacity` calls of every size against a model of the peer's queue (the cost
//! of each message and the capacity); the signal is checked after every step on both ends, and a maximum-size write is attempted whenever WRITABLE is up.
//! Negative control: `fault-writable-some-room` (the rule before OF3, room for some message) must fail it (`make os-models`).
//!
//! The acceptance checks of KLIM6 are here too: a capacity set by the reader bounds the queued cost (not a count), the minimum capacity still raises WRITABLE (KLIM14), and thousands of small messages queue.
mod common;
use abi::signals;
use abi::status::Status;
use abi::{limits, Handle};
use common::{Rng, SEEDS, STEPS};
use kcore::handle::HandleTable;
use kcore::ipc::{self, CHANNEL_CAPACITY_MIN, HANDLE_COST, MSG_OVERHEAD};

/// What a message of `len` data bytes and no handles costs the queue (IPK4: the heap it holds, its data block at the allocator's size for it).
fn cost(len: usize) -> usize {
    ipc::message_cost(len, 0)
}

/// The model: the room for a message of `len` bytes in a queue holding `q` (the data lengths) under `capacity`.
fn room(q: &[usize], capacity: usize, len: usize) -> bool {
    q.iter().map(|&l| cost(l)).sum::<usize>() + cost(len) <= capacity
}

/// The model of WRITABLE (KLIM14): room for `CHANNEL_CAPACITY_MIN` of cost, at every capacity.
fn writable_room(q: &[usize], capacity: usize) -> bool {
    q.iter().map(|&l| cost(l)).sum::<usize>() + CHANNEL_CAPACITY_MIN <= capacity
}

fn run(seed: u64) {
    let mut rng = Rng::new(seed);
    let mut own_reg = kcore::ipc::KOwned::new();
    let mut reg = own_reg.cx();
    let mut table = HandleTable::new(64);
    let (x, y) = ipc::channel_create(&mut reg, &mut table).unwrap();
    // model of the queue y reads (what x writes), and y's capacity
    let mut q: Vec<usize> = Vec::new();
    let mut capacity = limits::CHANNEL_CAPACITY_DEFAULT;
    let buf = vec![7u8; limits::MAX_MSG_BYTES];
    for step in 0..STEPS {
        let ctx = format!("seed {seed} step {step}");
        match rng.below(12) {
            0..=4 => {
                let len = match rng.below(6) {
                    0 => 0,
                    1 => 1 + rng.below(64) as usize,
                    2 => limits::MAX_MSG_BYTES,
                    3 => limits::MAX_MSG_BYTES - rng.below(8) as usize,
                    _ => rng.below(limits::MAX_MSG_BYTES as u64 + 1) as usize,
                };
                let r = ipc::channel_write(&mut reg, &mut table, x, &buf[..len], &[]);
                if room(&q, capacity, len) {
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
            9 => {
                // the reader sets its capacity: any figure from the least (one maximum message with its handles) to well past the default, lowering it below what is
                // queued included
                capacity = match rng.below(4) {
                    0 => CHANNEL_CAPACITY_MIN + rng.below(512) as usize,
                    1 => limits::CHANNEL_CAPACITY_DEFAULT,
                    2 => {
                        CHANNEL_CAPACITY_MIN + rng.below(2 * limits::MAX_MSG_BYTES as u64) as usize
                    }
                    _ => CHANNEL_CAPACITY_MIN + rng.below(1 << 20) as usize,
                };
                ipc::channel_set_capacity(&mut reg, &table, y, capacity as u64)
                    .unwrap_or_else(|e| panic!("{ctx}: set {capacity}: {e:?}"));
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
            writable_room(&q, capacity),
            "{ctx}: WRITABLE with {} messages queued, {} bytes, capacity {capacity}",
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
        // (KSC4: the cost kept with y's queue is the queue's sum, which is the model's)
        let yo = table.get(y).unwrap().obj;
        let sum: usize = q.iter().map(|&l| cost(l)).sum();
        assert_eq!(
            ipc::channel_queued_check(&reg, yo),
            Some((sum, sum)),
            "{ctx}: the queued cost kept is the sum"
        );
        assert_eq!(
            ipc::channel_state(&reg, yo),
            Some((sum, q.len(), capacity)),
            "{ctx}: the CHANNEL topic's figures"
        );
    }
}

#[test]
fn writable_is_room_for_a_maximum_message() {
    for seed in 0..SEEDS {
        run(seed);
    }
}

/// The edges at the default capacity: three maximum messages (the default is 212,992 cost bytes) leave no room for a fourth, the room left is what a smaller message fits in, and a queue of
/// empty messages is full when the cost of one more passes the capacity (there is no count).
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
    let default = limits::CHANNEL_CAPACITY_DEFAULT;
    // (three maximum messages and the rest: the room for a fourth is not there)
    for _ in 0..3 {
        ipc::channel_write(&mut reg, &mut table, x, &big, &[]).unwrap();
    }
    let left = default - 3 * cost(limits::MAX_MSG_BYTES);
    assert!(
        left < cost(limits::MAX_MSG_BYTES),
        "the default holds three maximum messages and not four"
    );
    assert!(!w(&reg, &table), "no room for a maximum message");
    assert_eq!(
        ipc::channel_write(&mut reg, &mut table, x, &big, &[]),
        Err(Status::ShouldWait)
    );
    // (IPK4: a data block is charged at the allocator's size for it, a power of two) the largest block whose cost is within what is left writes, the next does not
    assert!(
        cost(16384) > left && cost(8192) <= left,
        "the arithmetic of this test"
    );
    assert_eq!(
        ipc::channel_write(&mut reg, &mut table, x, &big[..16384], &[]),
        Err(Status::ShouldWait)
    );
    ipc::channel_write(&mut reg, &mut table, x, &big[..8192], &[]).unwrap();
    let mut more = 0;
    while ipc::channel_write(&mut reg, &mut table, x, &[], &[]).is_ok() {
        more += 1;
    }
    assert_eq!(
        more,
        (left - cost(8192)) / MSG_OVERHEAD,
        "the queue is full to the byte"
    );

    // a queue of empty messages fills at the capacity over their cost
    let (x, _y) = ipc::channel_create(&mut reg, &mut table).unwrap();
    let n = default / MSG_OVERHEAD;
    for i in 0..n {
        ipc::channel_write(&mut reg, &mut table, x, &[], &[])
            .unwrap_or_else(|e| panic!("message {i}: {e:?}"));
    }
    assert_eq!(
        ipc::channel_write(&mut reg, &mut table, x, &[], &[]),
        Err(Status::ShouldWait)
    );
}

/// KLIM6: the reader sets 1 MiB, and 16 messages of 64 KiB queue (their cost is a little over 64 KiB each, so the 17th passes the capacity): the capacity
/// bounds the cost, and the 17th is SHOULD_WAIT; a smaller capacity set after still lets the queue drain, and WRITABLE follows.
#[test]
fn capacity_bounds_queued_cost() {
    let mut own_reg = kcore::ipc::KOwned::new();
    let mut reg = own_reg.cx();
    let mut table = HandleTable::new(64);
    let (x, y) = ipc::channel_create(&mut reg, &mut table).unwrap();
    ipc::channel_set_capacity(&mut reg, &table, y, 1 << 20).unwrap();
    let big = vec![1u8; limits::MAX_MSG_BYTES];
    let fits = (1usize << 20) / cost(limits::MAX_MSG_BYTES);
    assert_eq!(
        fits, 15,
        "the arithmetic of this test: 16 messages of 64 KiB cost more than 1 MiB"
    );
    for i in 0..fits {
        ipc::channel_write(&mut reg, &mut table, x, &big, &[])
            .unwrap_or_else(|e| panic!("message {i}: {e:?}"));
    }
    assert_eq!(
        ipc::channel_write(&mut reg, &mut table, x, &big, &[]),
        Err(Status::ShouldWait)
    );
    // the capacity lowered below what is queued: writes wait until it drains; the signal is derived in the same take
    ipc::channel_set_capacity(&mut reg, &table, y, CHANNEL_CAPACITY_MIN as u64).unwrap();
    assert_eq!(
        ipc::signals_of(&reg, &table, x).unwrap() & signals::WRITABLE,
        0
    );
    assert_eq!(
        ipc::channel_write(&mut reg, &mut table, x, &[], &[]),
        Err(Status::ShouldWait),
        "the queue holds more than the capacity"
    );
    for _ in 0..fits {
        ipc::channel_read(&mut reg, &mut table, y, limits::MAX_MSG_BYTES, 0).unwrap();
    }
    assert_ne!(
        ipc::signals_of(&reg, &table, x).unwrap() & signals::WRITABLE,
        0,
        "drained: WRITABLE at the smallest capacity"
    );
    ipc::channel_write(&mut reg, &mut table, x, &[9], &[]).unwrap();
}

/// A table with `n` events to send, and the handles.
fn handles(reg: &mut kcore::ipc::Kobjs, table: &mut HandleTable, n: usize) -> Vec<Handle> {
    (0..n)
        .map(|_| ipc::event_create(reg, table).unwrap())
        .collect()
}

/// KLIM14: the least capacity is one maximum message with 253 handles: `channel_set_capacity` takes it exactly, the end is WRITABLE while the queue is
/// empty, and that message is accepted; then the queue is full and not WRITABLE until it is read.
#[test]
fn the_minimum_capacity_takes_a_maximum_message_with_253_handles() {
    let mut own_reg = kcore::ipc::KOwned::new();
    let mut reg = own_reg.cx();
    let mut table = HandleTable::new(1024);
    let (x, y) = ipc::channel_create(&mut reg, &mut table).unwrap();
    ipc::channel_set_capacity(&mut reg, &table, y, CHANNEL_CAPACITY_MIN as u64).unwrap();
    let w = |reg: &kcore::object::Registry<kcore::ipc::KObj>, table: &HandleTable| {
        ipc::signals_of(reg, table, x).unwrap() & signals::WRITABLE != 0
    };
    assert!(w(&reg, &table), "an empty queue is writable at the minimum");
    let hs = handles(&mut reg, &mut table, limits::MAX_MSG_HANDLES);
    let big = vec![0u8; limits::MAX_MSG_BYTES];
    ipc::channel_write(&mut reg, &mut table, x, &big, &hs).unwrap();
    assert!(!w(&reg, &table));
    assert_eq!(
        ipc::channel_write(&mut reg, &mut table, x, &[], &[]),
        Err(Status::ShouldWait)
    );
    ipc::channel_read(
        &mut reg,
        &mut table,
        y,
        limits::MAX_MSG_BYTES,
        limits::MAX_MSG_HANDLES,
    )
    .unwrap();
    assert!(w(&reg, &table), "read: writable again");
}

/// KLIM14: WRITABLE is room for `CHANNEL_CAPACITY_MIN` exactly: with a small message queued the end stops being WRITABLE at the capacity less the minimum, and
/// whenever it is WRITABLE a maximum message with 253 handles is accepted.
#[test]
fn writable_is_room_for_the_minimum_and_a_write_after_it_fits() {
    let mut own_reg = kcore::ipc::KOwned::new();
    let mut reg = own_reg.cx();
    let mut table = HandleTable::new(1024);
    let (x, y) = ipc::channel_create(&mut reg, &mut table).unwrap();
    let spare = ipc::message_cost(512, 0);
    ipc::channel_set_capacity(&mut reg, &table, y, (CHANNEL_CAPACITY_MIN + spare) as u64).unwrap();
    let w = |reg: &kcore::object::Registry<kcore::ipc::KObj>, table: &HandleTable| {
        ipc::signals_of(reg, table, x).unwrap() & signals::WRITABLE != 0
    };
    // a message of `spare` cost leaves room for the minimum exactly; the next size of block does not (a data block is charged as a power of two)
    assert_eq!(cost(512), spare);
    ipc::channel_write(&mut reg, &mut table, x, &vec![0u8; 512], &[]).unwrap();
    assert!(w(&reg, &table), "room for the minimum to the byte");
    ipc::channel_read(&mut reg, &mut table, y, limits::MAX_MSG_BYTES, 0).unwrap();
    ipc::channel_write(&mut reg, &mut table, x, &vec![0u8; 513], &[]).unwrap();
    assert!(!w(&reg, &table), "one byte short of the minimum");
    ipc::channel_read(&mut reg, &mut table, y, limits::MAX_MSG_BYTES, 0).unwrap();
    assert!(w(&reg, &table));
    let hs = handles(&mut reg, &mut table, limits::MAX_MSG_HANDLES);
    ipc::channel_write(
        &mut reg,
        &mut table,
        x,
        &vec![0u8; limits::MAX_MSG_BYTES],
        &hs,
    )
    .unwrap();
}

/// KLIM14: the minimum is derived: a maximum message's bytes, 253 handles at their cost, and the overhead.
#[test]
fn the_minimum_capacity_is_derived() {
    assert_eq!(
        CHANNEL_CAPACITY_MIN,
        ipc::message_cost(limits::MAX_MSG_BYTES, limits::MAX_MSG_HANDLES)
    );
    assert_eq!(HANDLE_COST, std::mem::size_of::<kcore::handle::Entry>());
    assert_eq!(HANDLE_COST, 24);
    // (IPK4: the data block and the block of handle entries are charged at the allocator's size for them: 65,536 and 253 * 24 = 6,072, a block of 8,192)
    assert_eq!(
        CHANNEL_CAPACITY_MIN,
        65_536 + 8_192 + MSG_OVERHEAD,
        "a maximum message, its 253 handles' block and the overhead"
    );
    assert_eq!(MSG_OVERHEAD, 616, "the overhead the figure is built on");
    assert_eq!(CHANNEL_CAPACITY_MIN, 74_344);
    const { assert!(limits::CHANNEL_CAPACITY_DEFAULT > CHANNEL_CAPACITY_MIN) };
}

/// KLIM6: there is no count of messages: 10,000 messages of 8 bytes queue at a capacity that holds them (their cost is the overhead of their two entries, a
/// little over a hundred bytes each), where the 129th was SHOULD_WAIT before, and they come out in order.
#[test]
fn thousands_of_small_messages_queue() {
    let mut own_reg = kcore::ipc::KOwned::new();
    let mut reg = own_reg.cx();
    reg.set_object_cap(1 << 20);
    let mut table = HandleTable::new(64);
    let (x, y) = ipc::channel_create(&mut reg, &mut table).unwrap();
    let n = 10_000usize;
    ipc::channel_set_capacity(&mut reg, &table, y, (n * cost(8)) as u64).unwrap();
    for i in 0..n {
        let m = (i as u64).to_le_bytes();
        ipc::channel_write(&mut reg, &mut table, x, &m, &[])
            .unwrap_or_else(|e| panic!("message {i}: {e:?}"));
    }
    assert_eq!(
        ipc::channel_write(&mut reg, &mut table, x, &[0; 8], &[]),
        Err(Status::ShouldWait)
    );
    let yo = table.get(y).unwrap().obj;
    assert_eq!(
        ipc::channel_state(&reg, yo),
        Some((n * cost(8), n, n * cost(8)))
    );
    for i in 0..n {
        let m = ipc::channel_read(&mut reg, &mut table, y, 8, 0).unwrap();
        assert_eq!(m.data, (i as u64).to_le_bytes(), "message {i}");
    }
    assert_eq!(ipc::channel_state(&reg, yo), Some((0, 0, n * cost(8))));
}

/// KLIM6: the arguments of `channel_set_capacity`, in order: BAD_HANDLE, WRONG_TYPE, ACCESS_DENIED without READ, INVALID_ARGS below `CHANNEL_CAPACITY_MIN`
/// (KLIM14: one maximum message with its handles); no maximum of its own.
#[test]
fn channel_set_capacity_checks_its_arguments_in_order() {
    let mut own_reg = kcore::ipc::KOwned::new();
    let mut reg = own_reg.cx();
    let mut table = HandleTable::new(64);
    let (_x, y) = ipc::channel_create(&mut reg, &mut table).unwrap();
    let ev = ipc::event_create(&mut reg, &mut table).unwrap();
    assert_eq!(
        ipc::channel_set_capacity(&mut reg, &table, Handle(0x7777), 4096),
        Err(Status::BadHandle)
    );
    assert_eq!(
        ipc::channel_set_capacity(&mut reg, &table, ev, 4096),
        Err(Status::WrongType)
    );
    let write_only = table
        .duplicate(&mut reg, y, abi::rights::Rights::WRITE)
        .unwrap_or_else(|e| panic!("duplicate: {e:?}"));
    // (the handle's rights before the figure: a figure that is wrong on a handle that cannot be used is ACCESS_DENIED)
    assert_eq!(
        ipc::channel_set_capacity(&mut reg, &table, write_only, 0),
        Err(Status::AccessDenied)
    );
    assert_eq!(
        ipc::channel_set_capacity(&mut reg, &table, y, 0),
        Err(Status::InvalidArgs)
    );
    assert_eq!(
        ipc::channel_set_capacity(&mut reg, &table, y, MSG_OVERHEAD as u64 + 1),
        Err(Status::InvalidArgs)
    );
    assert_eq!(
        ipc::channel_set_capacity(&mut reg, &table, y, CHANNEL_CAPACITY_MIN as u64 - 1),
        Err(Status::InvalidArgs)
    );
    ipc::channel_set_capacity(&mut reg, &table, y, CHANNEL_CAPACITY_MIN as u64).unwrap();
    ipc::channel_set_capacity(&mut reg, &table, y, u64::MAX).unwrap();
}
