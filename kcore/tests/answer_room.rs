//! A call that sleeps over a caller's answer holds none of the room that grows with the threads of the system (`Answer::take_room`). Every
//! sleeper that kept it held a wake vector for every thread: the heap grew with the square of the threads (`more_threads_than_the_old_stack_window_held`
//! on 4 GiB refused a spawn at 23,354 of 33,000 threads). A counting allocator says what is held.

use kcore::observe::Answer;
use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;

thread_local! {
    static HELD: Cell<i64> = const { Cell::new(0) };
}

fn add(d: i64) {
    let _ = HELD.try_with(|h| h.set(h.get() + d));
}

struct Counting;

// SAFETY: every call is passed to the system allocator unchanged; the counter is the thread's own cell.
unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, l: Layout) -> *mut u8 {
        add(l.size() as i64);
        System.alloc(l)
    }
    unsafe fn dealloc(&self, p: *mut u8, l: Layout) {
        add(-(l.size() as i64));
        System.dealloc(p, l)
    }
}

#[global_allocator]
static ALLOC: Counting = Counting;

fn held() -> i64 {
    HELD.with(Cell::get)
}

#[test]
fn a_sleeping_calls_answer_holds_no_room_that_grows_with_the_threads() {
    const THREADS: usize = 33_000;
    let before = held();
    let mut a = Answer::with_room(THREADS, 64).unwrap();
    assert!(held() - before >= (THREADS * 8) as i64, "the room is made");
    let room = a.take_room().expect("an empty answer gives its room");
    let at = held();
    drop(room);
    assert!(
        at - held() >= (THREADS * 8) as i64,
        "the room is the wake vector"
    );
    assert_eq!(held() - before, 0, "what the sleeper keeps holds no heap");
    assert!(a.take_room().is_none(), "there is no room to take twice");
}

#[test]
fn a_room_goes_back_without_an_allocation() {
    let mut a = Answer::with_room(1000, 8).unwrap();
    let mut b = Answer::new();
    let room = a.take_room().unwrap();
    let before = held();
    assert!(
        b.put_room(room).is_none(),
        "an answer with no room takes one"
    );
    assert_eq!(held(), before);
    // (an answer that has its room gives a second one back)
    let other = Answer::with_room(10, 1).unwrap().take_room().unwrap();
    assert!(b.put_room(other).is_some());
}

/// What a thread asleep on the hot path keeps of the heap for its call: the answer itself. The thread's record pays for a section for the call it
/// sleeps in (`KERNEL_THREAD_BYTES`), which this must stay within.
#[test]
fn what_a_sleeper_keeps_fits_the_threads_record() {
    use kcore::job::charged_bytes;
    let kept = charged_bytes(std::mem::size_of::<Answer>() as u64);
    let paid = charged_bytes(std::mem::size_of::<kcore::observe::Section>() as u64);
    assert!(
        kept <= paid && kept <= 256,
        "a sleeper keeps {kept} bytes, its record pays {paid}"
    );
}
