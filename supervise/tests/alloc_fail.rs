//! FA4: the restart history under the N-th-allocation-failure sweep. The room for the whole history is made when the supervisor is (a refusal there is
//! `NoMemory` and nothing else), and `on_exit` then allocates nothing, so a running supervisor is never taken down by a refused allocation.
use failalloc::sweep_eq;
use supervise::*;

#[global_allocator]
static A: failalloc::Failing = failalloc::Failing;

const POLICY: Policy = Policy {
    per_child: 100,
    per_child_window: 1000 * SEC,
    overall: 100,
    overall_window: 1000 * SEC,
    delays: [0, 0, 0],
};

#[test]
fn making_a_supervisor_is_all_or_nothing() {
    let s = sweep_eq(|| (), |_| Supervisor::new(POLICY, 3).map(|_| ()), |_| ());
    assert!(s.refusals > 0, "{s:?}");
}

#[test]
fn a_running_supervisor_asks_the_heap_for_nothing() {
    let mut s = Supervisor::new(POLICY, 3).unwrap();
    failalloc::start(0);
    failalloc::arm();
    let mut restarts = 0;
    // (as many exits as the policy grants, over the three children, and then the intensity that takes it down)
    for i in 0..400u64 {
        if let Action::Restart { .. } = s.on_exit((i % 3) as usize, i * SEC / 4, true) {
            restarts += 1;
        }
    }
    assert_eq!(failalloc::disarm(), 0, "an exit allocated");
    assert!(restarts > 0 && s.is_down());
}
