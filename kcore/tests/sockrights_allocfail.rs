//! OQ1 (OD464): the ring of rights records is **made once, with the end, in one allocation, and refused with a plain error** when the heap refuses it (`failalloc::sweep`, the single-failure
//! mode and the persistent one): `RightsQ::new` answers `NoMem`, never panics; and once made, a push, a take, a pop, a bound and an iteration **allocate nothing**, whatever the heap says
//! (a write that carries a handle never fails for memory, so the pair's maker paid at creation and nobody pays later).
use kcore::fmap::NoMem;
use kcore::sockbuf::RightsQ;

#[global_allocator]
static A: failalloc::Failing = failalloc::Failing;

#[test]
fn the_ring_is_one_allocation_refused_with_no_mem() {
    let stats = failalloc::sweep(
        || (),
        |_| RightsQ::<u64>::new().map(|_| ()),
        |_| (),
        |_, _, _, e| assert_eq!(*e, NoMem),
    );
    assert_eq!(stats.points, 1, "one allocation for the whole ring");
    assert!(stats.refusals >= 1, "the refusal is seen");
}

#[test]
fn a_made_ring_never_allocates() {
    let mut q = RightsQ::<u64>::new().unwrap();
    // (every operation, armed with an allocator that fails from the first allocation on)
    failalloc::start(1);
    failalloc::set_persist(true);
    failalloc::arm();
    let mut pos = 0u64;
    for round in 0..3u64 {
        for i in 0..abi::limits::SOCKET_RIGHTS_MAX as u64 {
            assert!(q.push(pos, 2, round * 100 + i).is_ok());
            pos += 2;
        }
        assert_eq!(q.push(pos, 2, 999), Err(999));
        assert_eq!(q.iter().count(), abi::limits::SOCKET_RIGHTS_MAX);
        let mut front = pos - 2 * abi::limits::SOCKET_RIGHTS_MAX as u64;
        for i in 0..abi::limits::SOCKET_RIGHTS_MAX as u64 {
            let (n, hit) = q.bound(front, 100);
            assert_eq!((n, hit), (2, true));
            front += n as u64;
            let got = if i % 2 == 0 {
                q.take_front_if_before(front)
            } else {
                q.pop()
            };
            assert_eq!(got, Some(round * 100 + i));
        }
    }
    let made = failalloc::disarm();
    failalloc::set_persist(false);
    failalloc::start(0);
    assert_eq!(made, 0, "no allocation after the ring was made");
}
