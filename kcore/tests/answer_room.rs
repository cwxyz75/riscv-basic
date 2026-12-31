//! A call that sleeps over a caller's answer holds none of its buffers (`Answer::take_bufs`: the removed-handle notes and the references owed, some
//! 12 KiB, which no job pays for). A counting allocator says what is held.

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
fn a_sleeping_calls_answer_holds_no_buffer() {
    let before = held();
    let mut a = Answer::new();
    a.fit().unwrap();
    let fitted = held() - before;
    assert!(fitted > 0, "the buffers are made");
    let bufs = a.take_bufs().expect("an empty answer gives its buffers");
    assert_eq!(
        held() - before,
        fitted,
        "they are held by whoever has them now"
    );
    assert!(a.take_bufs().is_none(), "there is nothing to take twice");
    drop(bufs);
    assert_eq!(held() - before, 0, "what the sleeper keeps holds no heap");
}

#[test]
fn buffers_go_back_without_an_allocation() {
    let mut a = Answer::new();
    let mut b = Answer::new();
    a.fit().unwrap();
    let bufs = a.take_bufs().unwrap();
    let before = held();
    assert!(
        b.put_bufs(bufs).is_none(),
        "an answer with no buffer takes them"
    );
    assert_eq!(held(), before);
    // (an answer that has its buffers gives a second set back)
    let mut c = Answer::new();
    c.fit().unwrap();
    assert!(b.put_bufs(c.take_bufs().unwrap()).is_some());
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
