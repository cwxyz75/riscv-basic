//! T248, TTB2: the donation graph allocates only when a thread's node is made (the thread record's, at spawn). A random walk of donate, revoke, set-base,
//! hand-over and leaving over a graph whose nodes were made first counts zero allocations: the nodes, the summaries of donors and the lists of donors are
//! all inside the thread records.

use kcore::donate::{self, host::HostGraph, Kind};
use std::alloc::{GlobalAlloc, Layout, System};

mod common;
use common::Rng;

thread_local! {
    static COUNT: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    static FAILING: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}
struct Counting;
// SAFETY: forwards to the system allocator; the counters are per thread.
unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, l: Layout) -> *mut u8 {
        if FAILING.with(|c| c.get()) {
            return std::ptr::null_mut();
        }
        COUNT.with(|c| c.set(c.get() + 1));
        System.alloc(l)
    }
    unsafe fn dealloc(&self, p: *mut u8, l: Layout) {
        System.dealloc(p, l)
    }
    unsafe fn realloc(&self, p: *mut u8, l: Layout, n: usize) -> *mut u8 {
        COUNT.with(|c| c.set(c.get() + 1));
        System.realloc(p, l, n)
    }
}
#[global_allocator]
static A: Counting = Counting;

fn allocs() -> usize {
    COUNT.with(|c| c.get())
}

#[test]
fn donating_revoking_handing_over_and_leaving_allocate_nothing() {
    for seed in 0..40 {
        let mut rng = Rng::new(seed);
        let mut g = HostGraph::new();
        for t in 1..=40u64 {
            g.add(t, (t % 30) as u8 + 1);
        }
        let s = &mut |_: kcore::donate::Change| {};
        // (a standard mutex may make its OS lock on first use on some hosts: the host's, not the graph's)
        for t in 1..=40u64 {
            donate::call_begin(&g, t, 0);
        }
        let mut spent = 0;
        for _ in 0..2000 {
            let (a, b) = (rng.below(40) + 1, rng.below(40) + 1);
            let at = allocs();
            match rng.below(6) {
                5 => {
                    // KSC3: the unlock's hand-over and the death's search for the PI futexes the owner held
                    donate::revoke(&g, b, s);
                    if let Some((x, kind)) = donate::first_donor(&g, a) {
                        if x != b {
                            donate::revoke_edge(&g, x, |o| o.to == a, s);
                            let _ = donate::donate(&g, (x, b), kind, s);
                        }
                    }
                }
                0 | 1 => {
                    let _ = donate::donate(&g, (a, b), Kind::Call, s);
                }
                2 => donate::revoke(&g, a, s),
                3 => donate::set_base(&g, a, ((b % 60) + 1) as u8, s),
                _ => {
                    donate::revoke(&g, a, s);
                    let _ = donate::first_donor(&g, a);
                }
            }
            spent += allocs() - at;
        }
        assert_eq!(spent, 0, "seed {seed}");
        g.audit().unwrap();
    }
}
