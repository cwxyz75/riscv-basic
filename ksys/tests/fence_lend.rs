//! T335 C (OD284), OMM2: a thread a walk's fence holds off lends its effective priority to the walker until it leaves its wait or the walk's end takes the
//! lend back (the donation graph, as a PI futex's waiter); the walk's end wakes exactly the threads asleep on its VMOs, however many, a thread whose
//! lend was refused among them, and no other donor of the walker. The family is a model here: its list of sleepers (`kcore::fence::VecSleepers`) and
//! the walker of each fenced VMO, as one hold of its lock would see them. (The order of a join against the end's bump is `kcore`'s `fence_model`.)
use kcore::donate::{self, host::HostGraph, Kind};
use kcore::fence::{collect, VecSleepers, BATCH};
use ksys::fence::{fence_join, fence_leave, fence_unlend, Entered};
use std::collections::HashMap;

const WALKER: u64 = 10;
const MID: u64 = 20;
const SRC: u64 = 0x100;
const CHILD: u64 = 0x200;

/// One family: its sleepers, the walker of each fenced VMO, and each thread's node (made at its join, as the kernel's on its stack).
struct Fam {
    s: VecSleepers,
    walkers: HashMap<u64, u64>,
    node: HashMap<u64, usize>,
}

fn world(sleepers: &[(u64, u8)]) -> (Fam, HostGraph) {
    let mut d = HostGraph::new();
    for &(t, prio) in [(WALKER, 5u8), (MID, 30)].iter().chain(sleepers) {
        d.add(t, prio);
    }
    let mut f = Fam {
        s: VecSleepers::default(),
        walkers: HashMap::new(),
        node: HashMap::new(),
    };
    f.walkers.insert(SRC, WALKER);
    f.walkers.insert(CHILD, WALKER);
    (f, d)
}

/// The fake VMOs of this model: their uid is their id.
fn vr(id: u64) -> kcore::aspace::VmoRef {
    kcore::aspace::VmoRef { id, uid: id }
}

/// Thread `me`'s access to `vmo` was refused, and no walk has ended since; it joins (one hold).
fn enter(f: &mut Fam, d: &HostGraph, me: u64, vmo: u64) -> Entered {
    let id = f.s.make(me, vr(vmo));
    f.node.insert(me, id);
    let holder = f.walkers.get(&vmo).map(|&w| Some(w));
    fence_join(&mut f.s, d, (id, me), Some((7, holder)), 7, &mut |_| {})
}

/// Thread `me` leaves its wait (woken or killed), as the kernel does after its sleep.
fn leave(f: &mut Fam, d: &HostGraph, me: u64) {
    if let Some(id) = f.node.remove(&me) {
        let woken = f.s.woken(id);
        fence_leave(&mut f.s, d, (id, me), woken, &mut |_| {});
    }
}

/// Is thread `me` asleep on a walk (linked)?
fn fenced(f: &Fam, me: u64) -> bool {
    f.node.get(&me).is_some_and(|&id| f.s.linked(id))
}

/// The walk of `walker` over `vmos` has ended (its last section ran): the end collects its sleepers (16 at a time), takes their lends back, and clears its
/// walker where it is still the walker.
fn end_walk_by(f: &mut Fam, d: &HostGraph, vmos: &[u64], walker: u64) -> Vec<u64> {
    let mut woken = Vec::new();
    // (bounded: a collection that kept giving the same threads would loop forever)
    for _ in 0..50 {
        let mut out = [0u64; BATCH];
        let refs: Vec<kcore::aspace::VmoRef> = vmos.iter().map(|&id| vr(id)).collect();
        let n = collect(&mut f.s, &refs, &mut out);
        for &t in &out[..n] {
            fence_unlend(d, t, walker, &mut |_| {});
        }
        woken.extend_from_slice(&out[..n]);
        if n < BATCH {
            break;
        }
    }
    for v in vmos {
        if f.walkers.get(v) == Some(&walker) {
            f.walkers.remove(v);
        }
    }
    woken.sort();
    woken
}

fn end_walk(f: &mut Fam, d: &HostGraph, vmos: &[u64]) -> Vec<u64> {
    end_walk_by(f, d, vmos, WALKER)
}

#[test]
fn a_held_off_thread_lends_its_priority_to_the_walker_until_the_walk_ends() {
    // a walker at 5, a busy thread at 30, a faulter at 50
    let (mut f, d) = world(&[(1, 50)]);
    let id = f.s.make(1, vr(SRC));
    f.node.insert(1, id);
    let mut changes = Vec::new();
    let e = fence_join(
        &mut f.s,
        &d,
        (id, 1),
        Some((0, Some(Some(WALKER)))),
        0,
        &mut |c| changes.push(c),
    );
    assert_eq!(e, Entered::Lent);
    assert!(fenced(&f, 1));
    assert_eq!(
        donate::eff(&d, WALKER),
        Some(50),
        "the walker runs at the held-off thread's priority"
    );
    assert!(
        donate::eff(&d, WALKER) > donate::eff(&d, MID),
        "and so before the busy thread"
    );
    assert!(
        changes.iter().any(|c| c.tid == WALKER && c.eff == 50),
        "the kernel is told"
    );
    // the walk ends: the sleeper is woken once, the lend goes, the walkers go
    assert_eq!(end_walk(&mut f, &d, &[SRC, CHILD]), vec![1]);
    assert!(!fenced(&f, 1));
    assert!(f.s.woken(id));
    assert_eq!(donate::eff(&d, WALKER), Some(5));
    assert!(f.walkers.is_empty(), "the walkers went");
    // its own leave after the wake changes nothing
    leave(&mut f, &d, 1);
    assert_eq!(donate::eff(&d, WALKER), Some(5));
    assert!(f.s.list.is_empty());
    d.audit().unwrap();
}

#[test]
fn a_join_after_a_walks_end_or_without_a_walker_does_not_link() {
    let (mut f, d) = world(&[(1, 50), (2, 50)]);
    // the access was refused with the count at 0; a walk ended since (the bump came first): not linked, nothing lent
    let id = f.s.make(1, vr(SRC));
    let e = fence_join(
        &mut f.s,
        &d,
        (id, 1),
        Some((1, Some(Some(WALKER)))),
        0,
        &mut |_| {},
    );
    assert_eq!(e, Entered::Ended);
    assert!(!f.s.linked(id));
    assert_eq!(donate::eff(&d, WALKER), Some(5));
    // a VMO no walk fences: nothing to sleep on
    assert_eq!(enter(&mut f, &d, 2, 0x999), Entered::NoWalk);
    assert!(!fenced(&f, 2));
    d.audit().unwrap();
}

#[test]
fn the_walker_runs_at_the_best_of_the_threads_it_holds_off_and_a_leaver_takes_its_lend_back() {
    let (mut f, d) = world(&[(1, 40), (2, 60), (3, 45)]);
    for (t, v) in [(1, SRC), (2, CHILD), (3, SRC)] {
        assert_eq!(enter(&mut f, &d, t, v), Entered::Lent);
    }
    assert_eq!(donate::eff(&d, WALKER), Some(60));
    // the best one leaves before the end (killed): off its list, its lend gone, the walker drops to the next best
    leave(&mut f, &d, 2);
    assert_eq!(donate::eff(&d, WALKER), Some(45));
    // one in the middle of a list leaves too: the list stays whole
    leave(&mut f, &d, 3);
    assert_eq!(
        end_walk(&mut f, &d, &[SRC, CHILD]),
        vec![1],
        "only the one left asleep"
    );
    assert_eq!(donate::eff(&d, WALKER), Some(5));
    d.audit().unwrap();
}

#[test]
fn the_walks_end_wakes_every_sleeper_however_many_and_no_other_donor() {
    // 100 sleepers (no table, no cap), and a thread lending to the walker for another reason (a channel_call client)
    let sleepers: Vec<(u64, u8)> = (100..200).map(|t| (t, 20)).collect();
    let (mut f, mut d) = world(&sleepers);
    d.add(7, 33);
    donate::donate(&d, (7, WALKER), Kind::Call, &mut |_| {}).unwrap();
    for &(t, _) in &sleepers {
        enter(&mut f, &d, t, if t % 2 == 0 { SRC } else { CHILD });
    }
    // a sleeper of another VMO of the family, another walk's, is not this end's
    d.add(300, 20);
    f.walkers.insert(0x300, MID);
    assert_eq!(enter(&mut f, &d, 300, 0x300), Entered::Lent);
    assert_eq!(
        end_walk(&mut f, &d, &[SRC, CHILD]),
        (100..200).collect::<Vec<_>>()
    );
    assert!(fenced(&f, 300), "the other VMO's sleeper stays");
    assert_eq!(
        donate::target(&d, 7),
        Some(WALKER),
        "the other donor still lends"
    );
    assert_eq!(donate::eff(&d, WALKER), Some(33));
    d.audit().unwrap();
}

#[test]
fn a_thread_whose_lend_is_refused_is_still_woken_and_a_foreign_lend_is_left_alone() {
    let (mut f, mut d) = world(&[(1, 40), (2, 40), (3, 40)]);
    // 1 already lends elsewhere (to MID): the graph refuses a second lend; it sleeps unlent, and its leave does not touch its lend to MID
    donate::donate(&d, (1, MID), Kind::Call, &mut |_| {}).unwrap();
    assert_eq!(enter(&mut f, &d, 1, SRC), Entered::Unlent);
    // the walker itself held off by its own walk: unlent
    assert_eq!(enter(&mut f, &d, WALKER, SRC), Entered::Unlent);
    leave(&mut f, &d, WALKER);
    // a chain into 3 as long as the graph allows: its lend is refused (TooDeep)
    let mut prev = 3;
    for t in 1000..1000 + kcore::donate::MAX_DONATION_DEPTH as u64 {
        d.add(t, 1);
        if donate::donate(&d, (t, prev), Kind::Call, &mut |_| {}).is_err() {
            break;
        }
        prev = t;
    }
    assert_eq!(
        enter(&mut f, &d, 3, CHILD),
        Entered::Unlent,
        "a chain too long"
    );
    assert_eq!(
        end_walk(&mut f, &d, &[SRC, CHILD]),
        vec![1, 3],
        "the unlent are woken with the rest"
    );
    leave(&mut f, &d, 1);
    assert_eq!(
        donate::target(&d, 1),
        Some(MID),
        "the lend to another thread stays"
    );
    d.audit().unwrap();
}

#[test]
fn a_sleeper_whose_walker_left_the_graph_leaves_cleanly() {
    let (mut f, d) = world(&[(1, 40)]);
    enter(&mut f, &d, 1, SRC);
    donate::gone(&d, WALKER, &mut |_| {});
    leave(&mut f, &d, 1);
    assert!(!fenced(&f, 1));
    assert_eq!(donate::target(&d, 1), None);
    assert!(end_walk(&mut f, &d, &[SRC, CHILD]).is_empty());
    d.audit().unwrap();
}

/// A walk's last section has run (its mark is down, the count bumped) but its end has not yet woken its sleepers when a second walk of the same VMO
/// puts its fence up and becomes the walker. Whichever end comes first wakes the first walk's sleeper, and that sleeper's own leave takes back its lend
/// to the first walker, never left in place. This order: the second walk ends first.
#[test]
fn a_second_walk_of_the_vmo_keeps_the_first_walks_sleepers_when_it_ends_first() {
    const W2: u64 = 11;
    let (mut f, d) = world(&[(1, 50), (2, 40), (W2, 6)]);
    assert_eq!(enter(&mut f, &d, 1, SRC), Entered::Lent);
    assert_eq!(donate::eff(&d, WALKER), Some(50));
    // the first walk's last section has run; before its end wakes anyone, W2 begins a walk of the same VMO
    f.walkers.insert(SRC, W2);
    assert_eq!(enter(&mut f, &d, 2, SRC), Entered::Lent);
    assert_eq!(
        donate::eff(&d, W2),
        Some(40),
        "a new sleeper lends to the new walker"
    );
    // W2's end comes first: it wakes both, and takes back only the lend made to it
    assert_eq!(
        end_walk_by(&mut f, &d, &[SRC], W2),
        vec![1, 2],
        "the first walk's sleeper is not lost"
    );
    assert_eq!(donate::eff(&d, W2), Some(6));
    assert_eq!(
        donate::eff(&d, WALKER),
        Some(50),
        "1's lend is to the first walker"
    );
    // each woken thread leaves: 1's lend to the first walker goes with it
    leave(&mut f, &d, 1);
    leave(&mut f, &d, 2);
    assert_eq!(
        donate::eff(&d, WALKER),
        Some(5),
        "no lend outlives its wait (DN3)"
    );
    // the first walk's end, late, finds nobody
    assert_eq!(end_walk(&mut f, &d, &[SRC, CHILD]), Vec::<u64>::new());
    assert!(f.walkers.is_empty(), "the walkers went");
    d.audit().unwrap();
}

/// The other order: the first walk's end wakes every sleeper of the VMO, the second walk's too; the second walk's sleeper, its walk still running, joins
/// it again and lends again, and the walker stays the second walk's until its end. A sleeper of the second walk killed mid-list leaves the list whole.
#[test]
fn a_second_walk_of_the_vmo_keeps_the_first_walks_sleepers_when_the_first_ends_first() {
    const W2: u64 = 11;
    let (mut f, d) = world(&[(1, 50), (2, 40), (3, 45), (W2, 6)]);
    assert_eq!(enter(&mut f, &d, 1, SRC), Entered::Lent);
    f.walkers.insert(SRC, W2);
    assert_eq!(enter(&mut f, &d, 2, SRC), Entered::Lent);
    assert_eq!(enter(&mut f, &d, 3, SRC), Entered::Lent);
    assert_eq!(donate::eff(&d, W2), Some(45));
    // 3 is killed in the middle of the list (2 before it): the list stays whole
    leave(&mut f, &d, 3);
    assert_eq!(donate::eff(&d, W2), Some(40));
    // the first walk's end: both remaining sleepers woken; only the lend to the first walker goes
    assert_eq!(end_walk(&mut f, &d, &[SRC, CHILD]), vec![1, 2]);
    assert_eq!(donate::eff(&d, WALKER), Some(5));
    assert_eq!(
        donate::eff(&d, W2),
        Some(40),
        "2's lend is to the second walker"
    );
    assert_eq!(
        f.walkers.get(&SRC),
        Some(&W2),
        "the second walk's walker stays"
    );
    leave(&mut f, &d, 1);
    // 2 leaves (its lend goes), finds its walk still running and joins it again
    leave(&mut f, &d, 2);
    assert_eq!(donate::eff(&d, W2), Some(6));
    assert_eq!(enter(&mut f, &d, 2, SRC), Entered::Lent);
    assert_eq!(donate::eff(&d, W2), Some(40));
    assert_eq!(end_walk_by(&mut f, &d, &[SRC], W2), vec![2]);
    leave(&mut f, &d, 2);
    assert_eq!(donate::eff(&d, W2), Some(6));
    assert!(f.walkers.is_empty());
    d.audit().unwrap();
}

/// NR2: a range call's holder is lent to as a walk's is, and a VMO whose holder is a thread that cannot be lent to (the idle hart's reclaim pass) is slept on all the
/// same, the sleeper lending nothing and woken at the end; a VMO that went is an end.
#[test]
fn a_range_holder_is_lent_to_and_an_unlendable_one_is_slept_on_without_a_lend() {
    let (mut f, d) = world(&[(1, 50), (2, 50), (3, 50)]);
    // (the holder of a decommit: a thread; its end counter at 4 when the call was refused and now)
    let id = f.s.make(1, vr(SRC));
    f.node.insert(1, id);
    assert_eq!(
        fence_join(
            &mut f.s,
            &d,
            (id, 1),
            Some((4, Some(Some(WALKER)))),
            4,
            &mut |_| {}
        ),
        Entered::Lent
    );
    assert_eq!(
        donate::eff(&d, WALKER),
        Some(50),
        "the decommit runs at the refused call's priority"
    );
    // (the idle pass: held, nobody to lend to)
    let id2 = f.s.make(2, vr(CHILD));
    f.node.insert(2, id2);
    assert_eq!(
        fence_join(
            &mut f.s,
            &d,
            (id2, 2),
            Some((4, Some(None))),
            4,
            &mut |_| {}
        ),
        Entered::Lent
    );
    assert!(fenced(&f, 2), "it sleeps all the same");
    // (a VMO that went: an end, nothing linked)
    let id3 = f.s.make(3, vr(0x300));
    assert_eq!(
        fence_join(&mut f.s, &d, (id3, 3), None, 4, &mut |_| {}),
        Entered::Ended
    );
    assert!(!f.s.linked(id3));
    // a second sleeper of the idle pass's VMO is killed: it leaves its list, and no lend is taken back (none was made)
    let id4 = f.s.make(3, vr(CHILD));
    f.node.insert(3, id4);
    assert_eq!(
        fence_join(
            &mut f.s,
            &d,
            (id4, 3),
            Some((4, Some(None))),
            4,
            &mut |_| {}
        ),
        Entered::Lent
    );
    assert!(fence_leave(&mut f.s, &d, (id4, 3), false, &mut |_| {}));
    assert!(!f.s.linked(id4), "killed off the list");
    assert!(fenced(&f, 2), "the other sleeper stays");
    // the ends wake exactly their VMO's sleepers
    assert_eq!(end_walk_by(&mut f, &d, &[SRC], WALKER), vec![1]);
    assert!(
        fenced(&f, 2),
        "the other VMO's sleeper is not woken by this end"
    );
    assert_eq!(donate::eff(&d, WALKER), Some(5));
    assert_eq!(end_walk_by(&mut f, &d, &[CHILD], 0), vec![2]);
    d.audit().unwrap();
}
