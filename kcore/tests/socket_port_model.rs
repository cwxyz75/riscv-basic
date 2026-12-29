//! Sockets and ports: hand-derived scenarios for every status in SYSCALLS.md, and a random
//! test of socket streams and port readiness against an independent reference model.
mod common;
use abi::limits::SOCKET_CAPACITY_DEFAULT as SOCKET_BUFFER;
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
        0,
        "ten bytes do not free a page"
    );
    assert_eq!(socket_read(&mut reg.cx(), &t, b, 4096).unwrap().len(), 4096);
    assert_eq!(
        signals_of(&reg.reg, &t, a).unwrap() & signals::WRITABLE,
        signals::WRITABLE,
        "a page was given back"
    );
    assert_eq!(
        socket_write(&mut reg.cx(), &t, a, &[1u8; 5000]),
        Ok(4096),
        "a short write: the page's room"
    );
    assert_eq!(
        socket_read(&mut reg.cx(), &t, b, SOCKET_BUFFER + 1),
        Err(Status::TooBig)
    );
    assert_eq!(socket_peek(&reg.reg, &t, b, 5), Ok(5));
    assert_eq!(
        socket_peek(&reg.reg, &t, b, SOCKET_BUFFER),
        Ok(SOCKET_BUFFER - 10),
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
        port_bind(&mut reg.cx(), &t, port, e, 1 << 17, 1),
        Err(Status::InvalidArgs),
        "not a signal"
    );
    assert_eq!(
        port_bind(&mut reg.cx(), &t, port, e, 1 << 14, 1),
        Err(Status::InvalidArgs),
        "bit 14 (PREFIX_FREE until OQ6) is retired"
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

/// IPK4 (OD406 (3)): an object takes at most `MAX_BINDINGS_PER_OBJECT` bindings (from every port together) and a port holds at most as many, which bounds a wake of the
/// object and the calls that walk a port's list, for a job with no queued-data limit: the bind past it is QUOTA and nothing changed, an unbind makes room again, and
/// the count is the object's, not the port's.
#[test]
fn an_object_takes_65536_bindings_and_no_more() {
    let (mut reg, mut t) = world();
    reg.cx().set_object_cap(1 << 20);
    let port = port_create(&mut reg.cx(), &mut t).unwrap();
    let port2 = port_create(&mut reg.cx(), &mut t).unwrap();
    let e = event_create(&mut reg.cx(), &mut t).unwrap();
    let e2 = event_create(&mut reg.cx(), &mut t).unwrap();
    let most = abi::limits::MAX_BINDINGS_PER_OBJECT as u64;
    assert_eq!(most, 65_536);
    for k in 0..most {
        port_bind(&mut reg.cx(), &t, port, e, 1 << 24, k).unwrap();
    }
    let held = reg.cx().queued_bytes_scan();
    assert_eq!(
        port_bind(&mut reg.cx(), &t, port, e, 1 << 24, most),
        Err(Status::Quota),
        "the same object's 65,537th, on the same port"
    );
    assert_eq!(
        port_bind(&mut reg.cx(), &t, port2, e, 1 << 24, 0),
        Err(Status::Quota),
        "the object's bindings are counted from every port"
    );
    assert_eq!(
        port_bind(&mut reg.cx(), &t, port, e2, 1 << 24, most),
        Err(Status::Quota),
        "a port holds no more than that either, of any objects"
    );
    assert_eq!(
        reg.cx().queued_bytes_scan(),
        held,
        "a refusal charges nothing"
    );
    port_bind(&mut reg.cx(), &t, port2, e2, 1 << 24, 0).expect("another object on another port");
    port_unbind(&mut reg.cx(), &t, port, 7).unwrap();
    port_bind(&mut reg.cx(), &t, port2, e, 1 << 24, 1).expect("room again after an unbind");
    assert_eq!(
        port_bind(&mut reg.cx(), &t, port, e, 1 << 24, 7),
        Err(Status::Quota),
        "and the room was one"
    );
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
    // errors: unknown key, unknown flag bits (16: ONESHOT, EDGE, BYTES and CAPPED are 1, 2, 4 and 8)
    assert_eq!(
        port_rearm_in(&mut reg.cx(), &t, port, 77, &mut jobs),
        Err(Status::InvalidArgs)
    );
    assert_eq!(
        port_bind_flags_in(&mut reg.cx(), &t, port, e, u64::from(m), 3, 16, &mut jobs),
        Err(Status::InvalidArgs)
    );
}

/// A random walk over two sockets and a port bound to the readable end, against a byte-queue model (the page-exact rules are `sockbuf_model`'s: here the
/// bytes and their order, READABLE, and WRITABLE as the call's own promise: up means a write of one byte is taken, down means it is refused).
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
                    let r = socket_write(&mut reg.cx(), &t, a, &data);
                    let took = match r {
                        Ok(k) => {
                            assert!(k <= n && (k > 0 || n == 0));
                            assert!(model.len() + k <= SOCKET_BUFFER + 4096);
                            model.extend(&data[..k]);
                            k
                        }
                        Err(e) => {
                            assert_eq!(e, Status::ShouldWait);
                            assert!(!model.is_empty(), "an empty socket takes a write");
                            0
                        }
                    };
                    next = next.wrapping_sub((n - took) as u8); // keep the stream contiguous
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
                    let up = signals_of(&reg.reg, &t, a).unwrap() & signals::WRITABLE != 0;
                    let one = socket_write(&mut reg.cx(), &t, a, &[0x5a]);
                    assert_eq!(one.is_ok(), up, "WRITABLE is a write of one byte taken");
                    if one.is_ok() {
                        model.push_back(0x5a);
                    }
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

/// IPK2: a socket's bytes are pages of the maker's job (`KernelBytes`), not `IpcBytes`, and not the system's queued-data meter; the pages go back at the
/// destruction of the ends.
#[test]
fn socket_pages_are_kernel_bytes_of_the_maker_and_go_back() {
    const COST: u64 = abi::limits::SOCKET_PAGE_COST;
    use kcore::job::Resource;
    let (mut w, a, b) = room::world(100);
    let before = w.kernel();
    assert_eq!(w.write(a, 3 * 4096), Ok(3 * 4096));
    assert_eq!(
        w.kernel(),
        before + 3 * COST,
        "three pages charged (the reserve was paid at creation)"
    );
    assert_eq!(w.jobs.usage(w.job).unwrap().get(Resource::IpcBytes), 0);
    assert_eq!(
        w.reg.cx().queued_bytes_scan(),
        0,
        "the system's queued-data meter is not touched"
    );
    assert_eq!(w.read(b, 4096).unwrap().len(), 4096);
    assert_eq!(w.kernel(), before + 2 * COST, "a page read is credited");
    w.t.close(&mut w.reg.cx(), a).unwrap();
    w.t.close(&mut w.reg.cx(), b).unwrap();
    assert_eq!(
        w.kernel(),
        0,
        "destruction credits the rest and the ends' own"
    );
}

/// IPK2 (ticket item 9): an end destroyed holding far more than `INLINE_DROP_PAGES` pages (its body frees some with the drop, the dying list the rest in
/// slices) credits every one, the reserve included, and a read in the middle of it makes no difference.
#[test]
fn an_end_destroyed_with_many_pages_credits_them_all() {
    const COST: u64 = abi::limits::SOCKET_PAGE_COST;
    let (mut w, a, b) = room::world(600);
    kcore::ipc::socket_set_capacity(&mut w.reg.cx(), &w.t, b, 4 << 20, 0).unwrap();
    let before = w.kernel();
    let mut put = 0usize;
    for _ in 0..300 {
        match w.write(a, 4096) {
            Ok(n) => put += n,
            Err(e) => panic!("{e:?} after {put}"),
        }
    }
    assert_eq!(put, 300 * 4096);
    assert_eq!(w.kernel(), before + 300 * COST, "300 pages charged");
    // (a read holds pages out while the end is closed from the other side: the pages out are the end's too)
    assert_eq!(w.read(b, 5000).unwrap().len(), 5000);
    w.t.close(&mut w.reg.cx(), a).unwrap();
    w.t.close(&mut w.reg.cx(), b).unwrap();
    assert_eq!(w.kernel(), 0, "every page and both reserves credited");
}

#[test]
fn half_close_ends_the_stream_one_way_only() {
    let (mut reg, mut t) = world();
    let (a, b) = socket_create(&mut reg.cx(), &mut t).unwrap();
    assert_eq!(socket_write(&mut reg.cx(), &t, a, b"req"), Ok(3));
    socket_shutdown(&mut reg.cx(), &t, a, abi::socket_shutdown_how::WRITE).unwrap();
    socket_shutdown(&mut reg.cx(), &t, a, abi::socket_shutdown_how::WRITE).unwrap(); // idempotent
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
        socket_shutdown(&mut reg.cx(), &t, ro, abi::socket_shutdown_how::WRITE),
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

// ---- NR14 (IPK2): a write refused for the maker's limit while the reader holds unread bytes is SHOULD_WAIT and lowers WRITABLE until a read gives back a page ----

mod room {
    use super::*;
    use kcore::job::{JobId, Jobs, Limits, Payer, Resource};

    pub struct W {
        pub reg: kcore::ipc::KOwned,
        pub t: HandleTable,
        pub jobs: Jobs,
        pub job: JobId,
    }

    /// A pair whose creating job has room for `extra` pages beyond the pair itself (the reserve of each end is paid at creation).
    pub fn world(extra: u64) -> (W, Handle, Handle) {
        const COST: u64 = abi::limits::SOCKET_PAGE_COST;
        let mut jobs = Jobs::new();
        let job = jobs.create(JobId::ROOT, Limits::UNLIMITED).unwrap();
        let mut reg = kcore::ipc::KOwned::new();
        let mut t = HandleTable::new(64);
        let (a, b) = {
            let mut q = Quota::new(&mut jobs, Payer::unpoliced(job));
            socket_create_in(&mut reg.cx(), &mut t, &mut q).unwrap()
        };
        let used = jobs.usage(job).unwrap().get(Resource::KernelBytes);
        jobs.set_limits(
            job,
            Limits {
                kernel_bytes: used + extra * COST,
                ..Limits::UNLIMITED
            },
        )
        .unwrap();
        (W { reg, t, jobs, job }, a, b)
    }

    impl W {
        pub fn write(&mut self, h: Handle, n: usize) -> Result<usize, Status> {
            socket_write_in(
                &mut self.reg.cx(),
                &self.t,
                h,
                &vec![1u8; n],
                0,
                &mut self.jobs,
            )
        }
        pub fn read(&mut self, h: Handle, n: usize) -> Result<Vec<u8>, Status> {
            socket_read_in(&mut self.reg.cx(), &self.t, h, n, &mut self.jobs)
        }
        pub fn writable(&self, h: Handle) -> bool {
            signals_of(&self.reg.reg, &self.t, h).unwrap() & signals::WRITABLE != 0
        }
        pub fn kernel(&self) -> u64 {
            self.jobs
                .usage(self.job)
                .unwrap()
                .get(Resource::KernelBytes)
        }
    }
}

#[test]
fn a_write_refused_for_the_limit_with_bytes_unread_is_should_wait_and_lowers_writable() {
    // (one page beyond the reserve: the first write is charged, the second takes the reserve, the third finds nothing)
    let (mut w, a, b) = room::world(1);
    assert_eq!(w.write(a, 4096), Ok(4096));
    assert_eq!(w.write(a, 4096), Ok(4096));
    assert!(
        !w.writable(a),
        "the reserve is in the queue: low until a page is given back"
    );
    assert_eq!(w.write(a, 1), Err(Status::ShouldWait));
    // a port bound to WRITABLE reports nothing
    let port = port_create(&mut w.reg.cx(), &mut w.t).unwrap();
    port_bind(&mut w.reg.cx(), &w.t, port, a, signals::WRITABLE, 7).unwrap();
    assert_eq!(port_poll(&mut w.reg.cx(), &w.t, port).unwrap(), None);
    // a second refusal changes nothing
    assert_eq!(w.write(a, 5), Err(Status::ShouldWait));
    assert!(!w.writable(a));
    // a read that gives no page back raises nothing
    assert_eq!(w.read(b, 10).unwrap().len(), 10);
    assert!(!w.writable(a));
    assert_eq!(port_poll(&mut w.reg.cx(), &w.t, port).unwrap(), None);
    // a read that gives a page back raises it, and the binding reports it
    assert_eq!(w.read(b, 4096).unwrap().len(), 4096);
    assert!(w.writable(a));
    assert!(port_poll(&mut w.reg.cx(), &w.t, port).unwrap().is_some());
    assert_eq!(w.read(b, 0), Ok(vec![]));
}

#[test]
fn an_empty_socket_takes_a_write_at_a_spent_quota() {
    // (no page beyond the reserve: the first write of up to a page goes in the reserve whatever the job says)
    let (mut w, a, b) = room::world(0);
    assert_eq!(w.write(a, 4096), Ok(4096));
    assert_eq!(
        w.write(a, 1),
        Err(Status::ShouldWait),
        "bytes unread: a read frees a page"
    );
    assert!(!w.writable(a));
    assert_eq!(w.read(b, 4096).unwrap().len(), 4096);
    // (the read gave the page back: the end is empty again, and takes a write again)
    assert_eq!(w.write(a, 100), Ok(100));
}

#[test]
fn an_edge_binding_reports_the_raise_once_and_a_close_replaces_writable() {
    let (mut w, a, b) = room::world(0);
    assert_eq!(w.write(a, 4096), Ok(4096));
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
    assert_eq!(
        port_poll(&mut w.reg.cx(), &w.t, port).unwrap(),
        None,
        "no page given back"
    );
    assert_eq!(w.read(b, 4096).unwrap().len(), 4086);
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
    assert_eq!(w.write(a, 4096), Ok(4096));
    assert_eq!(w.write(a, 1), Err(Status::ShouldWait));
    w.t.close(&mut w.reg.cx(), b).unwrap();
    assert!(port_poll(&mut w.reg.cx(), &w.t, port).unwrap().is_some());
    assert_eq!(w.write(a, 1), Err(Status::PeerClosed));
}

/// T409: a queue is filled to its capacity whatever the sizes of the writes that fill it. The capacity is counted in pages, and a write that began in the tail
/// page and went on into new pages used to leave the first of them with the bytes the tail had taken as a dead head (`start`), so a stream of writes of 1,460,
/// 5,000 or 10,000 bytes (what a network stack delivers) held only 62 to 82 percent of the capacity and WRITABLE stayed low with room in bytes. A queue that one
/// writer fills holds every byte of its pages but those of a read's partial page.
#[test]
fn a_queue_filled_by_writes_of_any_size_holds_its_whole_capacity() {
    const CAP: u64 = 400_000;
    for size in [
        1usize, 100, 255, 257, 1460, 4095, 4096, 4097, 5000, 8191, 10_000, 16_384, 16_385, 40_000,
        65_536,
    ] {
        let (mut w, a, b) = room::world(200);
        kcore::ipc::socket_set_capacity(&mut w.reg.cx(), &w.t, b, CAP, 0).unwrap();
        let cap = (CAP as usize).div_ceil(4096) * 4096;
        let mut held = 0usize;
        let mut stuck = 0;
        while stuck < 3 {
            match w.write(a, size) {
                Ok(n) => {
                    held += n;
                    stuck = 0;
                }
                Err(Status::ShouldWait) => stuck += 1,
                Err(e) => panic!("size {size}: {e:?} after {held}"),
            }
        }
        assert_eq!(
            held, cap,
            "writes of {size} bytes fill the queue to its capacity ({cap}), not to {held}"
        );
        assert!(!w.writable(a), "size {size}: full, so not writable");
        // and a read of all of it brings the room back
        let mut got = 0;
        while let Ok(v) = w.read(b, 65_536) {
            got += v.len();
        }
        assert_eq!(got, cap);
        assert!(w.writable(a), "size {size}: emptied, so writable");
    }
}

/// T409: writes staged for the tail the writer last saw, reads that change the tail under it (whole pages, a page's front, the end of the queue) and a second writer that
/// makes that sight stale lose and repeat no byte, in any order of sizes: a model queue of bytes says what every read returns, and what every write is told it took.
#[test]
fn writes_staged_for_a_tail_that_moved_keep_every_byte_in_order() {
    for seed in 0..SEEDS {
        let mut rng = Rng::new(seed + 17);
        let (mut w, a, b) = room::world(300);
        let cap = [4096u64, 20_000, 70_000, 400_000][rng.below(4) as usize];
        kcore::ipc::socket_set_capacity(&mut w.reg.cx(), &w.t, b, cap, 0).unwrap();
        // (a second handle to the writing end: its writes make the first's sight of the tail stale)
        let a2 = {
            let e = w.t.get(a).unwrap();
            w.t.insert(&mut w.reg.cx(), e.obj, Rights::SOCKET).unwrap()
        };
        let mut model: VecDeque<u8> = VecDeque::new();
        let mut next = 0u8;
        for _ in 0..STEPS {
            if rng.chance(60) {
                let n = [
                    1usize, 7, 255, 256, 257, 1460, 4095, 4096, 4097, 9000, 16_384, 33_000,
                ][rng.below(12) as usize];
                let data: Vec<u8> = (0..n).map(|i| next.wrapping_add(i as u8)).collect();
                let h = if rng.chance(25) { a2 } else { a };
                match socket_write_in(&mut w.reg.cx(), &w.t, h, &data, 0, &mut w.jobs) {
                    Ok(k) => {
                        assert!(k >= 1 && k <= n, "seed {seed}: took {k} of {n}");
                        model.extend(&data[..k]);
                        next = next.wrapping_add(k as u8);
                    }
                    Err(Status::ShouldWait) => {}
                    Err(e) => panic!("seed {seed}: write {e:?}"),
                }
            } else {
                let n = [1usize, 100, 4096, 5000, 20_000, 65_536][rng.below(6) as usize];
                match w.read(b, n) {
                    Ok(got) => {
                        assert!(!got.is_empty() && got.len() <= n);
                        let want: Vec<u8> = model.drain(..got.len()).collect();
                        assert_eq!(got, want, "seed {seed}: the bytes of a read");
                    }
                    Err(Status::ShouldWait) => {
                        assert!(model.is_empty(), "seed {seed}: nothing to read")
                    }
                    Err(e) => panic!("seed {seed}: read {e:?}"),
                }
            }
        }
        while let Ok(got) = w.read(b, 65_536) {
            let want: Vec<u8> = model.drain(..got.len()).collect();
            assert_eq!(got, want, "seed {seed}: the rest");
        }
        assert!(model.is_empty(), "seed {seed}: every byte came out");
    }
}
