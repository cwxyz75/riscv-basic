//! ODV4: the route's `aim` word, the lock-free look the waits of a grant's and a move's entry write make before they take the route table's lock
//! (`kcore::iovec::RouteWords::aim_ready`). A grant whose identity is still Opening on another hart holds its wait off the lock; once that hart opens it, the
//! step may go on; a move in flight holds a move's wait off; the route's end clears the word, and a stale word sends the wait to the lock.
use kcore::iodomain::DomainId;
use kcore::iovec::{Harts, Vectors};
use kcore::job::JobId;
use kcore::msiid::{MsiIds, Place, Route, Slot};

/// Two harts; the grant is placed on hart 1, which is asked (not this one, 0, which is not usable for a new identity here).
struct H;

impl Harts for H {
    fn here(&self) -> Option<u16> {
        Some(0)
    }
    fn usable(&self, f: u16) -> bool {
        f == 1
    }
    fn leaving(&self, _f: u16) -> bool {
        false
    }
    fn open_here(&mut self, _id: u16) {}
    fn ask(&mut self, _f: u16) {}
    fn file_page(&self, f: u16) -> u64 {
        0x2800_0000 + u64::from(f) * 4096
    }
}

#[test]
fn a_wait_looks_at_the_identity_it_waits_for_and_at_a_move_in_flight() {
    let mut ids = MsiIds::new(2, 63).unwrap();
    let mut vecs = Vectors::new(8).unwrap();
    let mut h = H;
    let v = vecs
        .grant_begin(&mut ids, &mut h, DomainId::from_raw(1), 0, JobId::ROOT)
        .unwrap();
    let rw = vecs.words();
    let idw = ids.words();
    let place = ids
        .places_of(Route::Vector(v.n))
        .map(|(p, _)| p)
        .next()
        .unwrap();
    assert_eq!(place.hart, 1);
    assert!(matches!(idw.slot(place), Some(Slot::Opening { .. })));
    assert!(
        !rw.aim_ready(&idw, v, false),
        "the grant's identity is not open: the wait holds off the lock"
    );
    assert!(!rw.aim_ready(&idw, v, true), "a grant is a step in flight");
    // hart 1 opens it
    ids.opened(place).unwrap();
    assert!(rw.aim_ready(&idw, v, false), "open: the step may go on");
    assert!(
        !rw.aim_ready(&idw, v, true),
        "the grant is still in flight for a move's wait"
    );
    vecs.unbusy(v);
    assert!(rw.aim_ready(&idw, v, true), "no move in flight");
    // a word of another generation, or none, says nothing: the lock answers
    let other = kcore::ipc::VectorRef {
        n: v.n,
        gen: v.gen.wrapping_add(1),
    };
    assert!(rw.aim_ready(&idw, other, false) && rw.aim_ready(&idw, other, true));
    // the route ends: nothing to wait for
    let _ = Place { hart: 0, id: 0 };
    vecs.grant_cancel(&mut ids, &mut h, v);
    assert!(rw.aim_ready(&idw, v, true));
}
