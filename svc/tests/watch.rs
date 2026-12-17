//! The ask to hear a held refusal delivered allocates nothing once a listener has kept its place, and an ask never lacks room for its
//! answer however the listeners come and go (the hole NoRoom was: a refusal held for a full channel, the heap refusing, and the room for the
//! answer asked for only then).
use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;
use svc::DeliveryWatch;

struct Counting;

thread_local! {
    static ALLOCS: Cell<usize> = const { Cell::new(0) };
    static REFUSE: Cell<bool> = const { Cell::new(false) };
}

unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, l: Layout) -> *mut u8 {
        ALLOCS.with(|a| a.set(a.get() + 1));
        if REFUSE.with(|r| r.get()) {
            return std::ptr::null_mut();
        }
        System.alloc(l)
    }
    unsafe fn dealloc(&self, p: *mut u8, l: Layout) {
        System.dealloc(p, l)
    }
    unsafe fn realloc(&self, p: *mut u8, l: Layout, n: usize) -> *mut u8 {
        ALLOCS.with(|a| a.set(a.get() + 1));
        if REFUSE.with(|r| r.get()) {
            return std::ptr::null_mut();
        }
        System.realloc(p, l, n)
    }
}

#[global_allocator]
static A: Counting = Counting;

fn allocs() -> usize {
    ALLOCS.with(|a| a.get())
}

#[test]
fn an_ask_and_its_delivery_allocate_nothing_while_the_heap_refuses() {
    let mut w = DeliveryWatch::new();
    for _ in 0..8 {
        assert!(w.reserve_slot());
    }
    // the heap refuses everything from here on
    REFUSE.with(|r| r.set(true));
    let before = allocs();
    for round in 0..200u64 {
        // each of the eight listeners asks, twice over (one answer not yet taken and a new ask), and the answers are delivered
        for k in 0..8 {
            assert!(w.ask(), "an ask has room for its answer");
            w.delivered(round * 8 + k);
            assert!(
                w.ask(),
                "and so has the ask made before the answer is taken"
            );
            w.cancel();
        }
        let mut n = 0;
        while w.pop().is_some() {
            n += 1;
        }
        assert_eq!(n, 8);
    }
    REFUSE.with(|r| r.set(false));
    assert_eq!(allocs(), before, "no allocation at all");
}

#[test]
fn a_listener_that_closes_with_an_answer_waiting_leaves_the_others_their_room() {
    let mut w = DeliveryWatch::new();
    assert!(w.reserve_slot() && w.reserve_slot());
    assert!(w.ask());
    w.delivered(1);
    // the first listener closes: its place goes, its answer stays until taken
    w.release_slot();
    assert!(w.ask(), "the other listener still has room for its ask");
    assert!(w.ask(), "and for the second of its two");
    w.delivered(2);
    w.delivered(3);
    assert_eq!(w.pop(), Some(3));
    assert_eq!(w.pop(), Some(2));
    assert_eq!(w.pop(), Some(1));
    assert_eq!(w.pop(), None);
}

#[test]
fn a_connection_that_kept_no_place_is_told_so_not_given_room_it_does_not_have() {
    let mut w = DeliveryWatch::new();
    assert!(!w.ask());
    REFUSE.with(|r| r.set(true));
    assert!(
        !w.reserve_slot(),
        "the heap refuses the place: the listener is refused"
    );
    REFUSE.with(|r| r.set(false));
}

#[test]
fn room_given_back_when_listeners_go_never_goes_below_the_places_that_remain() {
    let mut w = DeliveryWatch::new();
    for _ in 0..16 {
        assert!(w.reserve_slot());
    }
    for _ in 0..14 {
        w.release_slot();
    }
    assert_eq!(w.pop(), None, "nothing waits: the surplus room goes back");
    assert!(w.capacity() < 32, "it did");
    REFUSE.with(|r| r.set(true));
    assert!(w.ask() && w.ask(), "the two that remain keep their room");
    REFUSE.with(|r| r.set(false));
}

/// Popping with nothing waiting gives surplus room back without a reallocation that could abort: the heap refusing leaves the room as it was.
#[test]
fn giving_room_back_never_aborts_when_the_heap_refuses() {
    let mut w = DeliveryWatch::new();
    for _ in 0..16 {
        assert!(w.reserve_slot());
    }
    for _ in 0..14 {
        w.release_slot();
    }
    REFUSE.with(|r| r.set(true));
    assert_eq!(w.pop(), None);
    REFUSE.with(|r| r.set(false));
    REFUSE.with(|r| r.set(true));
    assert!(
        w.ask() && w.ask(),
        "the two that remain keep their room, however the shrink went"
    );
    REFUSE.with(|r| r.set(false));
}

/// A listener that closes with its answer still waiting does not take the room of the one made after it.
#[test]
fn a_listener_made_after_one_that_closed_with_an_answer_waiting_has_its_own_room() {
    let mut w = DeliveryWatch::new();
    assert!(w.reserve_slot() && w.reserve_slot());
    assert!(w.ask());
    w.delivered(1);
    w.release_slot();
    assert!(w.reserve_slot(), "a third listener is made");
    REFUSE.with(|r| r.set(true));
    // (the two listeners that remain, two asks each, with the old answer still waiting)
    for _ in 0..4 {
        assert!(w.ask(), "every ask has room");
    }
    REFUSE.with(|r| r.set(false));
}
