//! FA4: the restart history under the N-th-allocation-failure sweep. A history that cannot grow answers `Down(NoMemory)` (a supervisor that cannot count
//! its restarts does not restart), and what it had counted is what it had counted.
use failalloc::sweep_eq;
use supervise::*;

#[global_allocator]
static A: failalloc::Failing = failalloc::Failing;

#[test]
fn a_refused_history_is_down_for_no_memory_and_counts_what_it_counted() {
    let policy = Policy {
        per_child: 100,
        per_child_window: 1000 * SEC,
        overall: 100,
        overall_window: 1000 * SEC,
        delays: [0, 0, 0],
    };
    let mut refusals = 0;
    for existing in [0usize, 1, 7, 8, 9, 33] {
        let s = sweep_eq(
            || {
                let mut s = Supervisor::new(policy);
                for i in 0..existing {
                    s.on_exit(i % 3, i as u64 * SEC, true);
                }
                s
            },
            |s| match s.on_exit(1, 500 * SEC, true) {
                Action::Restart { .. } => Ok(()),
                Action::Down => {
                    assert_eq!(s.down_reason(), Some(DownReason::NoMemory));
                    Err(())
                }
            },
            |s| (s.recent(1, 500 * SEC), s.recent_overall(500 * SEC)),
        );
        refusals += s.refusals;
    }
    // (a history with room for one more asks the heap for nothing; one that is full, or empty, does)
    assert!(refusals > 0);
}
