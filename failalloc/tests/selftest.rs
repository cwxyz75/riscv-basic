//! `failalloc`'s own test (FA1): the sweep fails each allocation of an operation in turn and reports a refusal; the child runner reports an
//! operation that allocates infallibly as an **abort** in the child (the process dies when the allocator returns null), where a fallible one is
//! reported as having been refused and survived.
use failalloc::{child_spec, report_count, Runner};

#[global_allocator]
static A: failalloc::Failing = failalloc::Failing;

const FALLIBLE: &str = "fallible";
const INFALLIBLE: &str = "infallible";

fn scenario(name: &str) {
    failalloc::arm();
    let mut v: Vec<u64> = Vec::new();
    match name {
        FALLIBLE => {
            // (every allocation is asked for fallibly: a refusal is an `Err`, and the scenario goes on)
            for i in 0..8 {
                if v.try_reserve(1).is_ok() {
                    v.push(i);
                }
            }
        }
        INFALLIBLE => {
            // (`Vec::push` cannot report a refusal: the allocator's null is an abort)
            for i in 0..8 {
                v.push(i);
            }
        }
        _ => unreachable!(),
    }
    failalloc::disarm();
    report_count();
}

#[test]
fn child_entry() {
    if let Some(c) = child_spec() {
        failalloc::start(c.n);
        failalloc::set_persist(c.persist);
        scenario(&c.name);
    }
}

#[test]
fn an_infallible_allocation_is_reported_as_an_abort_in_the_child() {
    let report = Runner::from_env("child_entry")
        .only(None)
        .max(50)
        .run(&[FALLIBLE, INFALLIBLE]);
    assert!(
        report.summary.iter().any(|s| s.starts_with(FALLIBLE)),
        "the fallible scenario ran to its end: {:?}",
        report.summary
    );
    assert!(
        report.findings.iter().all(|f| f.contains(INFALLIBLE)),
        "only the infallible scenario is a finding: {:?}",
        report.findings
    );
    assert!(
        report
            .findings
            .iter()
            .any(|f| f.contains("the process aborted: an allocation on this path cannot fail")),
        "the abort is reported: {:?}",
        report.findings
    );
    // (the first allocation of the infallible scenario is where it dies)
    assert!(report
        .findings
        .iter()
        .any(|f| f.contains("failing allocation 1:")));
}

#[test]
fn the_sweep_fails_each_allocation_in_turn_and_compares_the_state() {
    // an operation that refuses cleanly: the state is the same after, so the sweep is quiet; it visits every allocation point
    let stats = failalloc::sweep_eq(
        Vec::<u64>::new,
        |v| {
            v.try_reserve(4).map_err(|_| ())?;
            v.try_reserve(1000).map_err(|_| ())?;
            Ok::<(), ()>(())
        },
        |v| v.len(),
    );
    assert_eq!(stats.points, 2);
    assert_eq!(stats.refusals, 4, "two points, each in both modes");
}

#[test]
#[should_panic(expected = "changed the state")]
fn the_sweep_catches_an_operation_that_changes_the_state_and_refuses() {
    failalloc::sweep_eq(
        || Vec::<u64>::with_capacity(1),
        |v| {
            v.push(1); // (the state changes, in the room it had, before the refusal below)
            v.try_reserve(1000).map_err(|_| ())
        },
        |v| v.len(),
    );
}
