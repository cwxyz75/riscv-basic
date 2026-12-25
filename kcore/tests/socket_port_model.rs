//! Sockets and ports: hand-derived scenarios for every status in SYSCALLS.md, and a random
//! test of socket streams and port readiness against an independent reference model.
mod common;
use abi::limits::SOCKET_BUFFER;
use abi::rights::Rights;
use abi::signals;
use abi::status::Status;
use abi::Handle;
use common::{Rng, SEEDS, STEPS};
use kcore::handle::HandleTable;
use kcore::ipc::*;
use std::collections::VecDeque;

/// `port_bind` with a 32-bit mask (the syscall's mask is 64 bits wide so that the kernel can
/// reject wider ones itself).
fn port_bind(
    reg: &mut kcore::ipc::Kobjs<'_>,
    t: &HandleTable,
    port: Handle,
    obj: Handle,
    mask: u32,
    key: u64,
) -> Result<(), Status> {
    kcore::ipc::port_bind(reg, t, port, obj, u64::from(mask), key)
}

fn world() -> (kcore::ipc::KOwned, HandleTable) {
    (
        kcore::ipc::KOwned::new(),
        HandleTable::new(kcore::handle::MAX_SLOTS),
    )
}

fn weaker(
    reg: &mut kcore::ipc::Kobjs<'_>,
    t: &mut HandleTable,
    h: Handle,
    rights: Rights,
) -> Handle {
    let e = t.get(h).unwrap();
    t.insert(reg, e.obj, rights).unwrap()
}

#[test]
fn socket_basics_and_end_of_stream() {
    let (mut reg, mut t) = world();
    let (a, b) = socket_create(&mut reg.cx(), &mut t).unwrap();
    assert_eq!(t.get(a).unwrap().rights, Rights::SOCKET);
    assert_eq!(
        socket_read(&mut reg.cx(), &t, b, 10),
        Err(Status::ShouldWait)
    );
    assert_eq!(socket_write(&mut reg.cx(), &t, a, b"hello"), Ok(5));
    assert_eq!(
        signals_of(&reg.reg, &t, b).unwrap() & signals::READABLE,
        signals::READABLE
    );
    assert_eq!(
        signals_of(&reg.reg, &t, a).unwrap() & signals::READABLE,
        0,
        "our own buffer is empty"
    );
    assert_eq!(socket_read(&mut reg.cx(), &t, b, 3).unwrap(), b"hel");
    assert_eq!(
        socket_read(&mut reg.cx(), &t, b, 10).unwrap(),
        b"lo",
        "short read"
    );
    assert_eq!(
        socket_read(&mut reg.cx(), &t, b, 0),
        Ok(vec![]),
        "max 0 is fine even when empty"
    );
    // data written before the peer closes can still be read; then the end of the stream
    assert_eq!(socket_write(&mut reg.cx(), &t, a, b"tail"), Ok(4));
    t.close(&mut reg.cx(), a).unwrap();
    let s = signals_of(&reg.reg, &t, b).unwrap();
    assert_eq!(
        s & (signals::READABLE | signals::PEER_CLOSED),
        signals::READABLE | signals::PEER_CLOSED
    );
    assert_eq!(socket_read(&mut reg.cx(), &t, b, 10).unwrap(), b"tail");
    assert_eq!(
        socket_read(&mut reg.cx(), &t, b, 10),
        Err(Status::PeerClosed),
        "end of stream"
    );
    assert_eq!(
        socket_write(&mut reg.cx(), &t, b, b"x"),
        Err(Status::PeerClosed)
    );
    assert_eq!(
        socket_write(&mut reg.cx(), &t, b, b""),
        Err(Status::PeerClosed),
        "even an empty write"
    );
}

#[test]
fn socket_buffer_limits_and_signals() {
    let (mut reg, mut t) = world();
    let (a, b) = socket_create(&mut reg.cx(), &mut t).unwrap();
    assert_eq!(
        signals_of(&reg.reg, &t, a).unwrap() & signals::WRITABLE,
        signals::WRITABLE
    );
    let big = vec![7u8; SOCKET_BUFFER];
    assert_eq!(socket_write(&mut reg.cx(), &t, a, &big), Ok(SOCKET_BUFFER));
    assert_eq!(
        signals_of(&reg.reg, &t, a).unwrap() & signals::WRITABLE,
        0,
        "full: not writable"
    );
    assert_eq!(
        socket_write(&mut reg.cx(), &t, a, b"x"),
        Err(Status::ShouldWait)
    );
    assert_eq!(
        socket_write(&mut reg.cx(), &t, a, b""),
        Ok(0),
        "an empty write is OK"
    );
    assert_eq!(
        socket_write(&mut reg.cx(), &t, a, &vec![0; SOCKET_BUFFER + 1]),
        Err(Status::TooBig)
    );
    assert_eq!(socket_read(&mut reg.cx(), &t, b, 10).unwrap().len(), 10);
    assert_eq!(
        signals_of(&reg.reg, &t, a).unwrap() & signals::WRITABLE,
        signals::WRITABLE,
        "room again"
    );
    assert_eq!(
        socket_write(&mut reg.cx(), &t, a, &[1u8; 100]),
        Ok(10),
        "a short write"
    );
    assert_eq!(
        socket_read(&mut reg.cx(), &t, b, SOCKET_BUFFER + 1),
        Err(Status::TooBig)
    );
    assert_eq!(socket_peek(&reg.reg, &t, b, 5), Ok(5));
    assert_eq!(
        socket_peek(&reg.reg, &t, b, SOCKET_BUFFER),
        Ok(SOCKET_BUFFER),
        "peek removes nothing"
    );
}

#[test]
fn socket_error_order() {
    let (mut reg, mut t) = world();
    let (a, _b) = socket_create(&mut reg.cx(), &mut t).unwrap();
    let e = event_create(&mut reg.cx(), &mut t).unwrap();
    let ro = weaker(&mut reg.cx(), &mut t, a, Rights::READ);
    let wo = weaker(&mut reg.cx(), &mut t, a, Rights::WRITE);
    assert_eq!(
        socket_write(&mut reg.cx(), &t, Handle(9999), b"x"),
        Err(Status::BadHandle)
    );
    assert_eq!(
        socket_write(&mut reg.cx(), &t, e, b"x"),
        Err(Status::WrongType)
    );
    assert_eq!(
        socket_write(&mut reg.cx(), &t, ro, b"x"),
        Err(Status::AccessDenied)
    );
    assert_eq!(
        socket_read(&mut reg.cx(), &t, wo, 1),
        Err(Status::AccessDenied)
    );
    assert_eq!(socket_read(&mut reg.cx(), &t, e, 1), Err(Status::WrongType));
    // rights are checked before sizes
    assert_eq!(
        socket_write(&mut reg.cx(), &t, ro, &vec![0; SOCKET_BUFFER + 1]),
        Err(Status::AccessDenied)
    );
}

#[test]
fn port_basics_levels_and_rotation() {
    let (mut reg, mut t) = world();
    let port = port_create(&mut reg.cx(), &mut t).unwrap();
    assert_eq!(t.get(port).unwrap().rights, Rights::PORT);
    let (a, b) = socket_create(&mut reg.cx(), &mut t).unwrap();
    let e1 = event_create(&mut reg.cx(), &mut t).unwrap();
    let e2 = event_create(&mut reg.cx(), &mut t).unwrap();
    port_bind(&mut reg.cx(), &t, port, b, signals::READABLE, 1).unwrap();
    port_bind(&mut reg.cx(), &t, port, e1, signals::USER_MASK & 1 << 24, 2).unwrap();
    port_bind(&mut reg.cx(), &t, port, e2, 1 << 24, 3).unwrap();
    assert_eq!(
        port_poll(&mut reg.cx(), &t, port),
        Ok(None),
        "nothing ready"
    );
    assert_eq!(signals_of(&reg.reg, &t, port).unwrap(), 0);
    socket_write(&mut reg.cx(), &t, a, b"x").unwrap();
    assert_eq!(
        signals_of(&reg.reg, &t, port).unwrap(),
        signals::READABLE,
        "a port is readable when a binding is"
    );
    assert_eq!(
        port_poll(&mut reg.cx(), &t, port),
        Ok(Some((1, signals::READABLE)))
    );
    assert_eq!(
        port_poll(&mut reg.cx(), &t, port),
        Ok(Some((1, signals::READABLE))),
        "level triggered: not consumed"
    );
    object_signal(&mut reg.cx(), &t, e1, 0, 1 << 24).unwrap();
    object_signal(&mut reg.cx(), &t, e2, 0, 1 << 24).unwrap();
    // three ready bindings are reported in turn (first come, first reported: a binding that stays ready goes behind the others)
    let mut seen = vec![];
    for _ in 0..6 {
        seen.push(port_poll(&mut reg.cx(), &t, port).unwrap().unwrap().0);
    }
    for k in [1u64, 2, 3] {
        assert_eq!(
            seen.iter().filter(|&&x| x == k).count(),
            2,
            "fair: {seen:?}"
        );
    }
    // observed is signals & mask: e1 also has a bit (25) that no binding watches, and no report shows it
    object_signal(&mut reg.cx(), &t, e1, 0, 1 << 25).unwrap();
    for _ in 0..6 {
        let r = port_poll(&mut reg.cx(), &t, port).unwrap().unwrap();
        let mask = if r.0 == 1 { signals::READABLE } else { 1 << 24 };
        assert!(r.1 & !mask == 0, "only masked bits are reported: {r:?}");
    }
}

#[test]
fn port_unbind_destroyed_objects_and_errors() {
    let (mut reg, mut t) = world();
    let port = port_create(&mut reg.cx(), &mut t).unwrap();
    let e = event_create(&mut reg.cx(), &mut t).unwrap();
    let e2 = event_create(&mut reg.cx(), &mut t).unwrap();
    let nowait = weaker(&mut reg.cx(), &mut t, e, Rights::SIGNAL);
    let nomanage = weaker(&mut reg.cx(), &mut t, port, Rights::WAIT);
    let nowait_port = weaker(&mut reg.cx(), &mut t, port, Rights::MANAGE);
    let m = 1u32 << 24;
    assert_eq!(
        port_bind(&mut reg.cx(), &t, Handle(9999), e, m, 1),
        Err(Status::BadHandle)
    );
    assert_eq!(
        port_bind(&mut reg.cx(), &t, port, Handle(9999), m, 1),
        Err(Status::BadHandle)
    );
    assert_eq!(
        port_bind(&mut reg.cx(), &t, e, e, m, 1),
        Err(Status::WrongType),
        "an event is no port"
    );
    assert_eq!(
        port_bind(&mut reg.cx(), &t, nomanage, e, m, 1),
        Err(Status::AccessDenied)
    );
    assert_eq!(
        port_bind(&mut reg.cx(), &t, port, nowait, m, 1),
        Err(Status::AccessDenied),
        "object needs WAIT"
    );
    assert_eq!(
        port_bind(&mut reg.cx(), &t, port, e, 0, 1),
        Err(Status::InvalidArgs),
        "empty mask"
    );
    assert_eq!(
        port_bind(&mut reg.cx(), &t, port, e, 1 << 14, 1),
        Err(Status::InvalidArgs),
        "not a signal"
    );
    assert_eq!(
        port_bind(&mut reg.cx(), &t, port, port, signals::READABLE, 1),
        Err(Status::InvalidArgs),
        "a port in a port"
    );
    port_bind(&mut reg.cx(), &t, port, e, m, 1).unwrap();
    assert_eq!(
        port_bind(&mut reg.cx(), &t, port, e2, m, 1),
        Err(Status::InvalidArgs),
        "duplicate key"
    );
    assert_eq!(
        port_unbind(&mut reg.cx(), &t, port, 9),
        Err(Status::InvalidArgs)
    );
    assert_eq!(
        port_unbind(&mut reg.cx(), &t, nomanage, 1),
        Err(Status::AccessDenied)
    );
    assert_eq!(
        port_poll(&mut reg.cx(), &t, nowait_port),
        Err(Status::AccessDenied),
        "poll needs WAIT"
    );
    assert_eq!(port_poll(&mut reg.cx(), &t, e), Err(Status::WrongType));
    object_signal(&mut reg.cx(), &t, e, 0, m).unwrap();
    assert_eq!(port_poll(&mut reg.cx(), &t, port), Ok(Some((1, m))));
    port_unbind(&mut reg.cx(), &t, port, 1).unwrap();
    assert_eq!(port_poll(&mut reg.cx(), &t, port), Ok(None), "unbound");
    // a destroyed object's binding disappears
    port_bind(&mut reg.cx(), &t, port, e, m, 5).unwrap();
    let ent = t.get(e).unwrap();
    t.close(&mut reg.cx(), e).unwrap();
    t.close(&mut reg.cx(), nowait).unwrap();
    assert!(!reg.cx().is_alive(ent.obj));
    assert_eq!(port_poll(&mut reg.cx(), &t, port), Ok(None));
    port_bind(&mut reg.cx(), &t, port, e2, m, 5)
        .expect("the key of a pruned binding is free again");
}

#[test]
fn port_bindings_have_no_fixed_cap() {
    // the limit is the job's quota (`job_ipc_quota.rs`), not a count: far more than the old 256 bind
    let (mut reg, mut t) = world();
    let port = port_create(&mut reg.cx(), &mut t).unwrap();
    let e = event_create(&mut reg.cx(), &mut t).unwrap();
    for k in 0..2000u64 {
        port_bind(&mut reg.cx(), &t, port, e, 1 << 24, k).unwrap();
    }
    port_unbind(&mut reg.cx(), &t, port, 7).unwrap();
    port_bind(&mut reg.cx(), &t, port, e, 1 << 24, 7).unwrap();
}

/// KW1 (AC7): a port's bindings are bounded by the system-wide queued-data backstop (each costs 32 bytes of it, as SYSCALLS.md says), so a job with
/// no queued-data limit still cannot grow one port's list (which `port_wait_many`, `object_signals` and every commit of a bound object walk) past a
/// figure the kernel fixes: the bind past the backstop is NO_MEMORY and nothing changed, and an unbind makes room again.
#[test]
fn port_bindings_stop_at_the_system_queued_data_backstop() {
    let (mut reg, mut t) = world();
    reg.cx().set_caps(16384, 64 * 32);
    let port = port_create(&mut reg.cx(), &mut t).unwrap();
    let e = event_create(&mut reg.cx(), &mut t).unwrap();
    let base = reg.cx().meter();
    let room = (64 * 32 - base) / 32;
    for k in 0..room as u64 {
        port_bind(&mut reg.cx(), &t, port, e, 1 << 24, k).unwrap();
    }
    let meter = reg.cx().meter();
    assert_eq!(
        port_bind(&mut reg.cx(), &t, port, e, 1 << 24, 9999),
        Err(Status::NoMemory),
        "past the backstop"
    );
    assert_eq!(reg.cx().meter(), meter, "nothing was charged");
    assert_eq!(
        port_unbind(&mut reg.cx(), &t, port, 9999),
        Err(Status::InvalidArgs),
        "nothing was bound"
    );
    port_unbind(&mut reg.cx(), &t, port, 0).unwrap();
    port_bind(&mut reg.cx(), &t, port, e, 1 << 24, 9999).expect("room again after an unbind");
}

#[test]
fn oneshot_bindings_deliver_once_until_rearmed() {
    let (mut reg, mut t) = world();
    let port = port_create(&mut reg.cx(), &mut t).unwrap();
    let e = event_create(&mut reg.cx(), &mut t).unwrap();
    let mut jobs = kcore::job::Jobs::new();
    let m = 1u32 << 24;
    port_bind_flags_in(
        &mut reg.cx(),
        &t,
        port,
        e,
        u64::from(m),
        1,
        abi::port_flags::ONESHOT,
        &mut jobs,
    )
    .unwrap();
    port_bind(&mut reg.cx(), &t, port, e, m, 2).unwrap(); // a level-triggered one on the same signal
    object_signal(&mut reg.cx(), &t, e, 0, 1 << 24).unwrap();
    // both are ready: the one-shot is reported once, the level binding keeps reporting
    let mut seen = vec![];
    for _ in 0..4 {
        seen.push(
            port_poll_in(&mut reg.cx(), &t, port, &mut jobs)
                .unwrap()
                .unwrap()
                .0,
        );
    }
    assert_eq!(seen.iter().filter(|&&k| k == 1).count(), 1, "{seen:?}");
    assert!(seen.iter().filter(|&&k| k == 2).count() >= 3, "{seen:?}");
    // while disarmed it is quiet even though the level is still high; re-arming makes it ready again
    port_unbind(&mut reg.cx(), &t, port, 2).unwrap();
    assert_eq!(
        port_poll_in(&mut reg.cx(), &t, port, &mut jobs).unwrap(),
        None
    );
    port_rearm_in(&mut reg.cx(), &t, port, 1, &mut jobs).unwrap();
    assert_eq!(
        port_poll_in(&mut reg.cx(), &t, port, &mut jobs)
            .unwrap()
            .unwrap()
            .0,
        1
    );
    assert_eq!(
        port_poll_in(&mut reg.cx(), &t, port, &mut jobs).unwrap(),
        None
    );
    // re-arming while the level is low delivers nothing until it rises
    object_signal(&mut reg.cx(), &t, e, 1 << 24, 0).unwrap();
    port_rearm_in(&mut reg.cx(), &t, port, 1, &mut jobs).unwrap();
    assert_eq!(
        port_poll_in(&mut reg.cx(), &t, port, &mut jobs).unwrap(),
        None
    );
    object_signal(&mut reg.cx(), &t, e, 0, 1 << 24).unwrap();
    assert_eq!(
        port_poll_in(&mut reg.cx(), &t, port, &mut jobs)
            .unwrap()
            .unwrap()
            .0,
        1
    );
    // errors: unknown key, unknown flag bits (4: ONESHOT and EDGE are 1 and 2)
    assert_eq!(
        port_rearm_in(&mut reg.cx(), &t, port, 77, &mut jobs),
        Err(Status::InvalidArgs)
    );
    assert_eq!(
        port_bind_flags_in(&mut reg.cx(), &t, port, e, u64::from(m), 3, 4, &mut jobs),
        Err(Status::InvalidArgs)
    );
}

/// A random walk over two sockets and a port bound to the readable end, against a
/// byte-queue model.
#[test]
fn random_socket_stream_against_a_model() {
    for seed in 0..SEEDS / 5 {
        let mut rng = Rng::new(seed);
        let (mut reg, mut t) = world();
        let (a, b) = socket_create(&mut reg.cx(), &mut t).unwrap();
        let port = port_create(&mut reg.cx(), &mut t).unwrap();
        port_bind(&mut reg.cx(), &t, port, b, signals::READABLE, 1).unwrap();
        let mut model: VecDeque<u8> = VecDeque::new();
        let mut next = 0u8;
        for _ in 0..STEPS {
            match rng.below(3) {
                0 => {
                    let n = rng.below(20_000) as usize;
                    let data: Vec<u8> = (0..n)
                        .map(|_| {
                            next = next.wrapping_add(1);
                            next
                        })
                        .collect();
                    let room = SOCKET_BUFFER - model.len();
                    let want = if n == 0 {
                        Ok(0)
                    } else if room == 0 {
                        Err(Status::ShouldWait)
                    } else {
                        Ok(room.min(n))
                    };
                    assert_eq!(socket_write(&mut reg.cx(), &t, a, &data), want);
                    if let Ok(k) = want {
                        model.extend(&data[..k]);
                    }
                    next = next.wrapping_sub((n - want.unwrap_or(0)) as u8); // keep the stream contiguous
                }
                1 => {
                    let max = rng.below(40_000) as usize;
                    let want = if max == 0 {
                        Ok(vec![])
                    } else if model.is_empty() {
                        Err(Status::ShouldWait)
                    } else {
                        Ok(model.drain(..max.min(model.len())).collect())
                    };
                    assert_eq!(socket_read(&mut reg.cx(), &t, b, max), want);
                }
                _ => {
                    let ready = !model.is_empty();
                    assert_eq!(
                        signals_of(&reg.reg, &t, b).unwrap() & signals::READABLE != 0,
                        ready
                    );
                    assert_eq!(port_poll(&mut reg.cx(), &t, port).unwrap().is_some(), ready);
                    assert_eq!(
                        signals_of(&reg.reg, &t, a).unwrap() & signals::WRITABLE != 0,
                        model.len() < SOCKET_BUFFER
                    );
                }
            }
        }
    }
}

#[test]
fn dead_bindings_vanish_at_once() {
    let (mut reg, mut t) = world();
    let port = port_create(&mut reg.cx(), &mut t).unwrap();
    let m = signals::READABLE | signals::PEER_CLOSED;
    let (a, b) = socket_create(&mut reg.cx(), &mut t).unwrap();
    port_bind(&mut reg.cx(), &t, port, b, m, 1).unwrap();
    t.close(&mut reg.cx(), b).unwrap();
    t.close(&mut reg.cx(), a).unwrap();
    assert_eq!(
        port_unbind(&mut reg.cx(), &t, port, 1),
        Err(Status::InvalidArgs),
        "already gone"
    );
    let (c, d) = socket_create(&mut reg.cx(), &mut t).unwrap();
    port_bind(&mut reg.cx(), &t, port, d, m, 1).expect("its key is free");
    // 256 dead bindings do not fill the port
    for k in 100..356u64 {
        let (x, y) = socket_create(&mut reg.cx(), &mut t).unwrap();
        port_bind(&mut reg.cx(), &t, port, y, m, k).unwrap();
        t.close(&mut reg.cx(), y).unwrap();
        t.close(&mut reg.cx(), x).unwrap();
    }
    let _ = c;
    port_bind(&mut reg.cx(), &t, port, d, m, 9999).expect("dead bindings are not counted");
    // a mask wider than 32 bits is INVALID_ARGS, after the handle and rights checks
    let e = event_create(&mut reg.cx(), &mut t).unwrap();
    assert_eq!(
        kcore::ipc::port_bind(&mut reg.cx(), &t, port, e, 1 << 32, 5),
        Err(Status::InvalidArgs)
    );
    assert_eq!(
        kcore::ipc::port_bind(&mut reg.cx(), &t, e, e, 1 << 32, 5),
        Err(Status::WrongType),
        "type first"
    );
}

#[test]
fn the_system_wide_buffer_budget_is_enforced() {
    use abi::limits::MAX_IPC_BYTES;
    let (mut reg, mut t) = world();
    let chunk = vec![1u8; SOCKET_BUFFER];
    let mut ends = vec![];
    let mut total = 0usize;
    // fill sockets until the budget is gone: a write never succeeds past it
    loop {
        let (a, b) = socket_create(&mut reg.cx(), &mut t).unwrap();
        match socket_write(&mut reg.cx(), &t, a, &chunk) {
            Ok(n) => total += n,
            Err(e) => {
                assert_eq!(e, Status::NoMemory, "budget exhausted is NO_MEMORY");
                break;
            }
        }
        ends.push((a, b));
        assert!(total <= MAX_IPC_BYTES);
    }
    assert!(
        total <= MAX_IPC_BYTES && total + SOCKET_BUFFER > MAX_IPC_BYTES,
        "filled to the brim: {total}"
    );
    assert_eq!(
        reg.cx().meter(),
        total,
        "the meter counts exactly what is queued"
    );
    // channels share the budget
    let (c, _d) = channel_create(&mut reg.cx(), &mut t).unwrap();
    let big = vec![0u8; 1000];
    let mut got = channel_write(&mut reg.cx(), &mut t, c, &big, &[]);
    while got.is_ok() {
        got = channel_write(&mut reg.cx(), &mut t, c, &big, &[]);
    }
    assert!(
        matches!(got, Err(Status::NoMemory) | Err(Status::ShouldWait)),
        "{got:?}"
    );
    // reading frees budget, destroying an endpoint frees what it held
    let (a, b) = ends[0];
    assert_eq!(socket_read(&mut reg.cx(), &t, b, 1000).unwrap().len(), 1000);
    assert_eq!(socket_write(&mut reg.cx(), &t, a, &[2u8; 400]), Ok(400));
    let before = reg.cx().meter();
    t.close(&mut reg.cx(), a).unwrap();
    t.close(&mut reg.cx(), b).unwrap();
    assert_eq!(
        reg.cx().meter(),
        before - (SOCKET_BUFFER - 1000 + 400),
        "destruction gives the bytes back"
    );
}

#[test]
fn half_close_ends_the_stream_one_way_only() {
    let (mut reg, mut t) = world();
    let (a, b) = socket_create(&mut reg.cx(), &mut t).unwrap();
    assert_eq!(socket_write(&mut reg.cx(), &t, a, b"req"), Ok(3));
    socket_shutdown(&mut reg.cx(), &t, a).unwrap();
    socket_shutdown(&mut reg.cx(), &t, a).unwrap(); // idempotent
                                                    // the peer sees WRITE_CLOSED (not PEER_CLOSED), drains the data, then end of stream
    let s = signals_of(&reg.reg, &t, b).unwrap();
    assert_eq!(s & signals::WRITE_CLOSED, signals::WRITE_CLOSED);
    assert_eq!(s & signals::PEER_CLOSED, 0);
    assert_eq!(
        s & signals::WRITABLE,
        signals::WRITABLE,
        "the peer may still write"
    );
    assert_eq!(socket_read(&mut reg.cx(), &t, b, 10).unwrap(), b"req");
    assert_eq!(
        socket_read(&mut reg.cx(), &t, b, 10),
        Err(Status::PeerClosed)
    );
    // the shut end cannot write any more, and is no longer WRITABLE ...
    assert_eq!(
        socket_write(&mut reg.cx(), &t, a, b"x"),
        Err(Status::BadState)
    );
    assert_eq!(signals_of(&reg.reg, &t, a).unwrap() & signals::WRITABLE, 0);
    // ... but it can still read the reply
    assert_eq!(socket_write(&mut reg.cx(), &t, b, b"resp"), Ok(4));
    assert_eq!(socket_read(&mut reg.cx(), &t, a, 10).unwrap(), b"resp");
    // the other direction is untouched: no end of stream on the shut end
    assert_eq!(
        socket_read(&mut reg.cx(), &t, a, 10),
        Err(Status::ShouldWait)
    );
    // rights and types
    let ro = weaker(&mut reg.cx(), &mut t, b, Rights::READ);
    assert_eq!(
        socket_shutdown(&mut reg.cx(), &t, ro),
        Err(Status::AccessDenied)
    );
}

/// AB4: `port_poll_many` is exactly that many `port_poll`s: a random walk over two identical worlds, one drained with the batch call,
/// the other with as many single polls as the batch gave (each binding at most once, never more than `max`).
#[test]
fn a_batch_wait_equals_that_many_single_waits() {
    for seed in 0..SEEDS {
        let mut rng = Rng::new(seed);
        let mut worlds: Vec<(kcore::ipc::KOwned, HandleTable, Handle, Vec<Handle>)> = (0..2)
            .map(|_| {
                let (mut reg, mut t) = world();
                let port = port_create(&mut reg.cx(), &mut t).unwrap();
                let events: Vec<Handle> = (0..6)
                    .map(|_| event_create(&mut reg.cx(), &mut t).unwrap())
                    .collect();
                (reg, t, port, events)
            })
            .collect();
        let mut jobs = kcore::job::Jobs::new();
        // the same random bindings in both
        for key in 1..=6u64 {
            let ev = rng.below(6) as usize;
            let flags = if rng.below(3) == 0 {
                abi::port_flags::ONESHOT
            } else {
                0
            };
            for (reg, t, port, events) in &mut worlds {
                port_bind_flags_in(
                    &mut reg.cx(),
                    t,
                    *port,
                    events[ev],
                    1 << 24,
                    key,
                    flags,
                    &mut jobs,
                )
                .unwrap();
            }
        }
        for _ in 0..STEPS {
            match rng.below(4) {
                0 | 1 => {
                    let ev = rng.below(6) as usize;
                    let (set, clear) = if rng.below(2) == 0 {
                        (1 << 24, 0)
                    } else {
                        (0, 1 << 24)
                    };
                    for (reg, t, _, events) in &mut worlds {
                        object_signal(&mut reg.cx(), t, events[ev], clear, set).unwrap();
                    }
                }
                2 => {
                    let key = 1 + rng.below(6);
                    for (reg, t, port, _) in &mut worlds {
                        let _ = port_rearm_in(&mut reg.cx(), t, *port, key, &mut jobs);
                    }
                }
                _ => {
                    let max = 1 + rng.below(8) as usize;
                    let (reg_a, t_a, port_a, _) = &mut worlds[0];
                    let many: Vec<(u64, u32)> =
                        port_poll_many_in(&mut reg_a.cx(), t_a, *port_a, &mut jobs, max, false)
                            .unwrap()
                            .into_iter()
                            .map(|i| match i {
                                PortItem::Signal { key, observed } => (key, observed),
                                PortItem::User { .. } => unreachable!("no packets are queued here"),
                            })
                            .collect();
                    let (reg_b, t_b, port_b, _) = &mut worlds[1];
                    // the same number of single polls (one more would take a binding twice); when the batch found nothing, one poll must find nothing too
                    if many.is_empty() {
                        assert_eq!(
                            port_poll_in(&mut reg_b.cx(), t_b, *port_b, &mut jobs).unwrap(),
                            None,
                            "seed {seed}: the batch found nothing and a single poll did"
                        );
                    }
                    let single: Vec<(u64, u32)> = (0..many.len())
                        .map(|_| {
                            port_poll_in(&mut reg_b.cx(), t_b, *port_b, &mut jobs)
                                .unwrap()
                                .unwrap()
                        })
                        .collect();
                    let keys: Vec<u64> = many.iter().map(|g| g.0).collect();
                    assert!(
                        keys.iter().enumerate().all(|(i, k)| !keys[..i].contains(k)),
                        "each binding at most once: {keys:?}"
                    );
                    assert_eq!(many, single, "seed {seed}, max {max}");
                }
            }
        }
    }
}

#[test]
fn a_batch_wait_checks_its_handle_like_a_single_one() {
    let (mut reg, mut t) = world();
    let port = port_create(&mut reg.cx(), &mut t).unwrap();
    let e = event_create(&mut reg.cx(), &mut t).unwrap();
    let nowait = weaker(&mut reg.cx(), &mut t, port, Rights::MANAGE);
    assert_eq!(
        port_poll_many(&mut reg.cx(), &t, Handle(0), 4),
        Err(Status::BadHandle)
    );
    assert_eq!(
        port_poll_many(&mut reg.cx(), &t, e, 4),
        Err(Status::WrongType)
    );
    assert_eq!(
        port_poll_many(&mut reg.cx(), &t, nowait, 4),
        Err(Status::AccessDenied)
    );
    assert_eq!(
        port_poll_many(&mut reg.cx(), &t, port, 4),
        Ok(vec![]),
        "nothing ready"
    );
}

// ---- NR14: a write refused for room while the reader holds unread bytes is SHOULD_WAIT and lowers WRITABLE until the next read ----

mod room {
    use super::*;
    use kcore::job::{JobId, Jobs, Limits, Payer, Resource};

    pub struct W {
        pub reg: kcore::ipc::KOwned,
        pub t: HandleTable,
        pub jobs: Jobs,
        pub job: JobId,
    }

    /// A pair whose creating job has `quota` bytes of queued IPC.
    pub fn world(quota: u64) -> (W, Handle, Handle) {
        let mut jobs = Jobs::new();
        let job = jobs
            .create(
                JobId::ROOT,
                Limits {
                    ipc_bytes: quota,
                    ..Limits::UNLIMITED
                },
            )
            .unwrap();
        let mut reg = kcore::ipc::KOwned::new();
        let mut t = HandleTable::new(64);
        let (a, b) = {
            let mut q = Quota::new(&mut jobs, Payer::unpoliced(job));
            socket_create_in(&mut reg.cx(), &mut t, &mut q).unwrap()
        };
        (W { reg, t, jobs, job }, a, b)
    }

    impl W {
        pub fn write(&mut self, h: Handle, n: usize) -> Result<usize, Status> {
            socket_write_in(
                &mut self.reg.cx(),
                &self.t,
                h,
                &vec![1u8; n],
                &mut self.jobs,
            )
        }
        pub fn read(&mut self, h: Handle, n: usize) -> Result<Vec<u8>, Status> {
            socket_read_in(&mut self.reg.cx(), &self.t, h, n, &mut self.jobs)
        }
        pub fn writable(&self, h: Handle) -> bool {
            signals_of(&self.reg.reg, &self.t, h).unwrap() & signals::WRITABLE != 0
        }
        pub fn used(&self) -> u64 {
            self.jobs.usage(self.job).unwrap().get(Resource::IpcBytes)
        }
    }
}

#[test]
fn a_write_refused_for_room_with_bytes_unread_is_should_wait_and_lowers_writable() {
    let (mut w, a, b) = room::world(1000);
    assert_eq!(w.write(a, 1000), Ok(1000));
    assert!(w.writable(a), "the buffer has room: nothing refused yet");
    assert_eq!(
        w.write(a, 1),
        Err(Status::ShouldWait),
        "the quota ended it and the reader holds bytes: a read will free room"
    );
    assert!(!w.writable(a), "WRITABLE is low until the next read");
    // a port bound to WRITABLE reports nothing
    let port = port_create(&mut w.reg.cx(), &mut w.t).unwrap();
    port_bind(&mut w.reg.cx(), &w.t, port, a, signals::WRITABLE, 7).unwrap();
    assert_eq!(port_poll(&mut w.reg.cx(), &w.t, port).unwrap(), None);
    // a second refusal changes nothing
    assert_eq!(w.write(a, 5), Err(Status::ShouldWait));
    assert!(!w.writable(a));
    let _ = b;
}

#[test]
fn a_read_raises_writable_after_a_room_refusal() {
    let (mut w, a, b) = room::world(1000);
    assert_eq!(w.write(a, 1000), Ok(1000));
    assert_eq!(w.write(a, 1), Err(Status::ShouldWait));
    let port = port_create(&mut w.reg.cx(), &mut w.t).unwrap();
    port_bind(&mut w.reg.cx(), &w.t, port, a, signals::WRITABLE, 7).unwrap();
    assert_eq!(port_poll(&mut w.reg.cx(), &w.t, port).unwrap(), None);
    assert_eq!(w.read(b, 10).unwrap().len(), 10);
    assert!(w.writable(a), "the read raised WRITABLE");
    assert!(
        port_poll(&mut w.reg.cx(), &w.t, port).unwrap().is_some(),
        "and the binding reports it: a writer waiting on it is woken"
    );
    assert_eq!(w.write(a, 50), Ok(10), "the room the read made");
    assert_eq!(w.write(a, 1), Err(Status::ShouldWait));
    assert!(!w.writable(a), "refused again: low again");
    // a read that takes nothing (empty read, max 0) does not raise it
    assert_eq!(w.read(b, 0), Ok(vec![]));
    assert!(!w.writable(a));
}

#[test]
fn a_room_refusal_with_nothing_unread_is_quota_and_leaves_writable() {
    // the job's quota is spent through another socket: nothing a read of this one frees
    let mut w = room::world(1000).0;
    let (a, b) = {
        let mut q = Quota::new(&mut w.jobs, kcore::job::Payer::unpoliced(w.job));
        socket_create_in(&mut w.reg.cx(), &mut w.t, &mut q).unwrap()
    };
    let (c, _d) = {
        let mut q = Quota::new(&mut w.jobs, kcore::job::Payer::unpoliced(w.job));
        socket_create_in(&mut w.reg.cx(), &mut w.t, &mut q).unwrap()
    };
    assert_eq!(w.write(c, 1000), Ok(1000));
    assert_eq!(w.write(a, 1), Err(Status::Quota));
    assert!(
        w.writable(a),
        "WRITABLE stays: no read of this socket can help"
    );
    let _ = b;
}

/// A random walk against a reference model of the rule, over two socket pairs of one job (so the quota is shared): a refusal for the quota sets the
/// receiving end's flag iff it holds bytes (else QUOTA); a read of n > 0 clears it; WRITABLE is `queued < SOCKET_BUFFER && !flag`.
#[test]
fn random_room_refusals_against_a_model() {
    for seed in 0..SEEDS / 5 {
        let mut rng = Rng::new(seed);
        let quota = 3000usize;
        let (mut w, a, b) = room::world(quota as u64);
        let (c, d) = {
            let mut q = Quota::new(&mut w.jobs, kcore::job::Payer::unpoliced(w.job));
            socket_create_in(&mut w.reg.cx(), &mut w.t, &mut q).unwrap()
        };
        // (writer, reader) of each pair; queued bytes and the refused flag at each reader
        let ends = [(a, b), (c, d)];
        let (mut queued, mut flag) = ([0usize; 2], [false; 2]);
        for _ in 0..STEPS {
            let i = rng.below(2) as usize;
            let (wr, rd) = ends[i];
            match rng.below(4) {
                0 | 1 => {
                    let n = 1 + rng.below(1500) as usize;
                    let used: usize = queued.iter().sum();
                    let room = (quota - used).min(SOCKET_BUFFER - queued[i]);
                    let want = if SOCKET_BUFFER == queued[i] {
                        Err(Status::ShouldWait)
                    } else if room == 0 && queued[i] > 0 {
                        flag[i] = true;
                        Err(Status::ShouldWait)
                    } else if room == 0 {
                        Err(Status::Quota)
                    } else {
                        Ok(room.min(n))
                    };
                    assert_eq!(w.write(wr, n), want, "queued {queued:?}");
                    if let Ok(k) = want {
                        queued[i] += k;
                    }
                }
                2 => {
                    let n = rng.below(1500) as usize;
                    if queued[i] == 0 && n > 0 {
                        assert_eq!(w.read(rd, n), Err(Status::ShouldWait));
                    } else {
                        let want = n.min(queued[i]);
                        assert_eq!(w.read(rd, n).unwrap().len(), want);
                        queued[i] -= want;
                        if want > 0 {
                            flag[i] = false;
                        }
                    }
                }
                _ => {}
            }
            for (j, &(wr, _)) in ends.iter().enumerate() {
                assert_eq!(
                    w.writable(wr),
                    queued[j] < SOCKET_BUFFER && !flag[j],
                    "pair {j}: queued {queued:?} flag {flag:?}"
                );
            }
            assert_eq!(w.used(), queued.iter().sum::<usize>() as u64);
        }
    }
}

#[test]
fn the_system_budget_is_should_wait_with_bytes_unread_and_no_memory_without() {
    let (mut w, a, b) = room::world(u64::MAX);
    let (c, _d) = {
        let mut q = Quota::new(&mut w.jobs, kcore::job::Payer::unpoliced(w.job));
        socket_create_in(&mut w.reg.cx(), &mut w.t, &mut q).unwrap()
    };
    assert_eq!(w.write(a, 1000), Ok(1000));
    w.reg.cx().set_caps(1 << 20, 1000); // (the budget is spent)
    assert_eq!(
        w.write(a, 1),
        Err(Status::ShouldWait),
        "bytes unread: a read frees budget"
    );
    assert!(!w.writable(a));
    assert_eq!(
        w.write(c, 1),
        Err(Status::NoMemory),
        "nothing unread at c's reader"
    );
    assert!(w.writable(c));
    assert_eq!(w.read(b, 10).unwrap().len(), 10);
    assert!(w.writable(a), "the read raised WRITABLE");
}

#[test]
fn an_edge_binding_reports_the_raise_once_and_a_close_replaces_writable() {
    let (mut w, a, b) = room::world(1000);
    assert_eq!(w.write(a, 1000), Ok(1000));
    let port = port_create(&mut w.reg.cx(), &mut w.t).unwrap();
    let mut jobs = kcore::job::Jobs::new();
    port_bind_flags_in(
        &mut w.reg.cx(),
        &w.t,
        port,
        a,
        u64::from(signals::WRITABLE | signals::PEER_CLOSED),
        5,
        abi::port_flags::EDGE,
        &mut jobs,
    )
    .unwrap();
    let _ = port_poll(&mut w.reg.cx(), &w.t, port); // (the bind's own initial report, if any)
    assert_eq!(w.write(a, 1), Err(Status::ShouldWait));
    assert_eq!(port_poll(&mut w.reg.cx(), &w.t, port).unwrap(), None);
    assert_eq!(w.read(b, 0), Ok(vec![]));
    assert_eq!(
        port_poll(&mut w.reg.cx(), &w.t, port).unwrap(),
        None,
        "a read of nothing raises nothing"
    );
    assert_eq!(w.read(b, 10).unwrap().len(), 10);
    assert!(
        port_poll(&mut w.reg.cx(), &w.t, port).unwrap().is_some(),
        "the raise"
    );
    assert_eq!(
        port_poll(&mut w.reg.cx(), &w.t, port).unwrap(),
        None,
        "once"
    );
    // refused again, then the reader closes: PEER_CLOSED replaces WRITABLE and wakes the waiter
    assert_eq!(w.write(a, 20), Ok(10));
    assert_eq!(w.write(a, 1), Err(Status::ShouldWait));
    w.t.close(&mut w.reg.cx(), b).unwrap();
    assert!(port_poll(&mut w.reg.cx(), &w.t, port).unwrap().is_some());
    assert_eq!(w.write(a, 1), Err(Status::PeerClosed));
}
