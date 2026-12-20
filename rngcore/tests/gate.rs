//! The read gate of the random service (NR13): every order of the seed arriving, the device failing and reads that wait or not, against what each read must get.

use rngcore::gate::{Admit, Gate};

#[derive(Clone, Copy, Debug)]
enum Ev {
    Seed,
    Fail,
    Read(bool),
}

/// The model: what a read gets given what has happened.
#[derive(Clone, Copy, PartialEq, Debug)]
enum M {
    Seeding,
    Seeded,
    Cannot,
}

fn walk(g: Gate, m: M, trace: &mut Vec<Ev>, left: usize) {
    if left == 0 {
        return;
    }
    for e in [Ev::Seed, Ev::Fail, Ev::Read(false), Ev::Read(true)] {
        let (mut g, mut m) = (g, m);
        trace.push(e);
        match e {
            Ev::Seed => {
                let held = g.seeded();
                assert_eq!(held, m == M::Seeding, "{trace:?}");
                if m == M::Seeding {
                    m = M::Seeded;
                }
            }
            Ev::Fail => {
                let refused = g.failed();
                assert_eq!(refused, m == M::Seeding, "{trace:?}");
                if m == M::Seeding {
                    m = M::Cannot;
                }
            }
            Ev::Read(nowait) => {
                let want = match (m, nowait) {
                    (M::Seeded, _) => Admit::Serve,
                    (M::Cannot, _) => Admit::Cannot,
                    (M::Seeding, true) => Admit::NotYet,
                    (M::Seeding, false) => Admit::Hold,
                };
                assert_eq!(g.admit(nowait), want, "{trace:?}");
            }
        }
        walk(g, m, trace, left - 1);
        trace.pop();
    }
}

#[test]
fn every_order_gives_each_read_what_the_seed_state_says() {
    walk(Gate::new(true), M::Seeding, &mut Vec::new(), 8);
}

#[test]
fn no_device_keeps_saying_so_for_both_kinds_of_read() {
    let mut g = Gate::new(false);
    for _ in 0..3 {
        assert_eq!(g.admit(false), Admit::Cannot);
        assert_eq!(g.admit(true), Admit::Cannot);
    }
    assert!(!g.seeded() || g.admit(false) == Admit::Cannot);
    assert_eq!(
        g.admit(false),
        Admit::Cannot,
        "a seed that cannot come is not made up"
    );
}

#[test]
fn a_failed_reseed_changes_nothing() {
    let mut g = Gate::new(true);
    assert!(g.seeded());
    assert!(!g.failed());
    assert_eq!(g.admit(false), Admit::Serve);
}
