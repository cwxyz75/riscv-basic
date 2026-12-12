//! The lock-order checker's table (SCHED-SMP-SPEC 3.3, 3.4): every ordered pair of classes, every triple, the
//! equal-class rules, reentrancy and the depth limit.
use klock::{Class, Held, MAX_HELD};

fn held_with(classes: &[(Class, u32)]) -> Held {
    let mut h = Held::new();
    for &(c, i) in classes {
        h.check(c, i).expect("the setup order is legal");
        h.push(c, i);
    }
    h
}

#[test]
fn every_pair_of_classes_follows_the_hierarchy() {
    for &a in &Class::ALL {
        let h = held_with(&[(a, 0)]);
        for &b in &Class::ALL {
            let ok = h.check(b, 0).is_ok();
            // later classes are fine; the same class only if reentrant (a recursive take); an earlier class never
            let want = b > a || (b == a && a.reentrant());
            assert_eq!(ok, want, "holding {a:?}, taking {b:?}");
        }
    }
}

/// The classes of SCHED-SMP-SPEC 3.3 that may be held twice (ascending instance), and the two that are reentrant, written out here
/// rather than read from `Class`: the table below is the oracle the checker is held to.
const TWO: [Class; 7] = [
    Class::Ht,
    Class::Obj,
    Class::As,
    Class::Rq,
    Class::Kstack,
    Class::Futex,
    Class::Pi,
];
const REENTRANT: [Class; 2] = [Class::Obj0, Class::Uart];
/// The order of SCHED-SMP-SPEC 3.3 as amended (OBJ for the old LEGACY, L20; IOMMU between KSTACK and FRAME, IOMMU-SPEC 11.1; PALLOC after HEAP, T271), written
/// out: the oracle's order, not `Class`'s.
const ORDER: [Class; 30] = [
    Class::Obj0,
    Class::Collector,
    Class::Ht,
    Class::Proc,
    Class::Thread,
    Class::Aia,
    Class::IrqSrc,
    Class::Obj,
    Class::Portq,
    Class::Timerq,
    Class::Cputimers,
    Class::As,
    Class::Procs,
    Class::Futex,
    Class::Vmo,
    Class::VmoStore,
    Class::Job,
    Class::Pi,
    Class::Tt,
    Class::Rq,
    Class::Kstack,
    Class::Iodom,
    Class::Iommu,
    Class::SlotGrow,
    Class::Frame,
    Class::Heap,
    Class::Palloc,
    Class::Entropy,
    Class::Uart,
    Class::SlotList,
];
/// How many of a two-at-a-time class one hart may hold: three stack locks (T224), two of the others (the address spaces too: AS1, T335).
fn most(c: Class) -> usize {
    match c {
        Class::Kstack => 3,
        _ => 2,
    }
}

fn rank(c: Class) -> usize {
    ORDER.iter().position(|&d| d == c).unwrap()
}

#[test]
fn the_order_is_the_written_one() {
    assert_eq!(Class::ALL, ORDER);
    for &c in &TWO {
        assert_eq!(c.most_at_once(), most(c), "{c:?}");
    }
}

/// SCHED-SMP-SPEC 3.3 and 3.4: holding `(a, ia)`, taking `(b, ib)` is legal when `b` comes later, or it is the same class and the
/// class is reentrant (a recursive take), or the same class held two at a time and a greater instance.
fn the_table_allows((a, ia): (Class, u32), (b, ib): (Class, u32)) -> bool {
    rank(b) > rank(a) || (b == a && (REENTRANT.contains(&b) || (TWO.contains(&b) && ib > ia)))
}

#[test]
fn every_ordered_pair_matches_the_table() {
    // every class held, every class taken, at the instances that tell the equal-class rules apart (the same, above, below)
    let mut pairs = 0;
    for &a in &Class::ALL {
        for ia in 0..3u32 {
            let h = held_with(&[(a, ia)]);
            for &b in &Class::ALL {
                for ib in 0..3u32 {
                    let want = the_table_allows((a, ia), (b, ib));
                    assert_eq!(
                        h.check(b, ib).is_ok(),
                        want,
                        "holding {a:?} {ia}, taking {b:?} {ib}"
                    );
                    if let Err(v) = h.check(b, ib) {
                        // the report names the pair
                        assert_eq!(
                            (v.held, v.held_instance, v.taking, v.instance),
                            (a, ia, b, ib)
                        );
                    }
                    pairs += 1;
                }
            }
        }
    }
    assert_eq!(pairs, 30 * 30 * 9);
    // and the class's own answers are the table's
    for &c in &Class::ALL {
        assert_eq!(c.allows_two(), TWO.contains(&c), "{c:?} allows two");
        assert_eq!(c.reentrant(), REENTRANT.contains(&c), "{c:?} reentrant");
    }
}

#[test]
fn every_ordered_pair_under_a_held_chain_matches_the_table() {
    // two held (any legal pair), a third taken: the check is against everything held, which for a legal stack is its top
    for &a in &Class::ALL {
        for &b in &Class::ALL {
            if !the_table_allows((a, 0), (b, 1)) || a == b && REENTRANT.contains(&a) {
                continue;
            }
            let h = held_with(&[(a, 0), (b, 1)]);
            for &c in &Class::ALL {
                for ic in 0..3u32 {
                    let mut want = the_table_allows((b, 1), (c, ic));
                    if a == b && c == b && TWO.contains(&c) {
                        // "two means two": a third of the class is refused, except the stack locks
                        want &= most(c) > 2;
                    }
                    assert_eq!(
                        h.check(c, ic).is_ok(),
                        want,
                        "holding {a:?} 0, {b:?} 1, taking {c:?} {ic}"
                    );
                }
            }
        }
    }
}

/// Run `f` and say whether it panicked.
fn panics(f: impl FnOnce() + std::panic::UnwindSafe) -> bool {
    std::panic::catch_unwind(f).is_err()
}

#[test]
fn a_release_of_an_unheld_lock_panics_for_every_class_but_the_console() {
    // (T85 (5): the release was lenient for the reentrant classes while the big lock's hand-overs made an exact count hard; they ended
    // with L20, so only the console stays lenient: a panic breaks its lock with the line half written, T240)
    for &c in &Class::ALL {
        let lenient = c == Class::Uart;
        assert_eq!(
            panics(move || Held::new().pop(c, 0)),
            !lenient,
            "{c:?} released, never taken"
        );
        assert_eq!(
            panics(move || {
                let mut h = held_with(&[(c, 0)]);
                h.pop(c, 0);
                h.pop(c, 0);
            }),
            !lenient,
            "{c:?} released twice"
        );
        assert_eq!(
            panics(move || {
                let mut h = held_with(&[(c, 1)]);
                h.pop(c, 2);
            }),
            !lenient,
            "{c:?} released at another instance"
        );
        if REENTRANT.contains(&c) {
            // a recursive take is not pushed again, so it is released once: the second release is one too many
            assert_eq!(
                panics(move || {
                    let mut h = held_with(&[(c, 0)]);
                    h.check(c, 0).unwrap();
                    h.push(c, 0);
                    h.pop(c, 0);
                    assert!(h.is_empty());
                    h.pop(c, 0);
                }),
                !lenient,
                "{c:?} taken twice, released twice"
            );
        }
    }
    // the lenient one leaves the stack as it was
    let mut h = held_with(&[(Class::Obj0, 0), (Class::Heap, 0)]);
    h.pop(Class::Uart, 0);
    assert_eq!(h.len(), 2);
}

#[test]
fn the_run_queue_class_may_be_taken_twice_in_ascending_instance_order() {
    let h = held_with(&[(Class::Rq, 1)]);
    assert!(h.check(Class::Rq, 2).is_ok(), "ascending hart index");
    assert!(h.check(Class::Rq, 1).is_err(), "the same instance again");
    assert!(h.check(Class::Rq, 0).is_err(), "descending");
    // no other class allows two
    for &c in &Class::ALL {
        if !TWO.contains(&c) && !c.reentrant() {
            let h = held_with(&[(c, 1)]);
            assert!(h.check(c, 2).is_err(), "{c:?} never two");
        }
    }
}

#[test]
fn two_run_queues_means_two() {
    let mut h = Held::new();
    h.check(Class::Rq, 0).unwrap();
    h.push(Class::Rq, 0);
    h.check(Class::Rq, 1).unwrap();
    h.push(Class::Rq, 1);
    assert!(
        h.check(Class::Rq, 2).is_err(),
        "a third run-queue lock is refused"
    );
}

#[test]
#[should_panic(expected = "does not hold")]
fn releasing_a_lock_that_is_not_held_is_a_bug() {
    let mut h = Held::new();
    h.pop(Class::Obj0, 0);
}

#[test]
fn a_chain_is_checked_against_everything_held() {
    // the nestings of 3.3: LEGACY, OBJ, JOB, RQ, HEAP, UART
    let mut h = Held::new();
    for &c in &[
        Class::Obj0,
        Class::As,
        Class::Job,
        Class::Rq,
        Class::Heap,
        Class::Uart,
    ] {
        h.check(c, 0).unwrap();
        h.push(c, 0);
    }
    // anything earlier than the top is refused, and so is anything not above it (the one class after UART is the leaf `SlotList`, OSP5)
    for &c in &Class::ALL {
        if c != Class::Uart && c != Class::SlotList {
            assert!(h.check(c, 0).is_err(), "{c:?} under a held UART");
        }
    }
    assert!(h.check(Class::SlotList, 0).is_ok(), "the leaf after UART");
    assert!(
        h.check(Class::Uart, 0).is_ok(),
        "the console line is reentrant (a panic prints under it)"
    );
    // a recursive take of the legacy lock under a later one is the wrong order (HEAP then BKL)
    assert!(h.check(Class::Obj0, 0).is_err());
}

#[test]
fn releases_make_room_again() {
    let mut h = held_with(&[(Class::Obj0, 0), (Class::Futex, 3)]);
    assert!(h.check(Class::As, 0).is_err(), "AS after FUTEX");
    h.pop(Class::Futex, 3);
    assert!(h.check(Class::As, 0).is_ok(), "AS after only OBJ");
    h.pop(Class::Obj0, 0);
    assert!(h.is_empty());
    assert!(h.check(Class::Obj0, 0).is_ok());
}

#[test]
fn a_lock_can_be_released_out_of_order() {
    let mut h = held_with(&[(Class::As, 0), (Class::Futex, 0), (Class::Heap, 0)]);
    h.pop(Class::Futex, 0); // a guard dropped before the later ones
    assert_eq!(h.len(), 2);
    assert!(h.holds(Class::As) && h.holds(Class::Heap) && !h.holds(Class::Futex));
    // (`holds_either` is the two `holds` in one pass)
    assert!(h.holds_either(Class::Futex, Class::Heap) && h.holds_either(Class::As, Class::Futex));
    assert!(!h.holds_either(Class::Futex, Class::Obj0));
    assert!(
        h.check(Class::Futex, 0).is_err(),
        "FUTEX under HEAP is still wrong"
    );
}

#[test]
#[should_panic(expected = "locks held")]
fn more_than_eight_locks_is_a_bug() {
    let mut h = Held::new();
    for i in 0..(MAX_HELD as u32 + 1) {
        // (a made-up chain of RQ instances: legal by the table, too deep for the checker)
        h.push(Class::Rq, i);
    }
}

#[test]
fn the_class_numbers_are_the_documented_ones() {
    // SCHED-SMP-SPEC 3.3 numbers them in order, 1 to 24 (OSP5: `SlotList` 24, the leaf after every other; OSP2, 2026-12-06: the old global `OBJ` is `Obj0`, class 1; `Collector`, `Ht`, the per-object `Obj`, `Portq`, `Timerq` and `SlotGrow` are new), since the amendment of 2026-11-23 (the object lock, OBJ, is class 1 and the old LEGACY slot is gone), IOMMU-SPEC 11.1 (IOMMU between KSTACK and FRAME, IOMMU5) and the amendment of 2026-11-30 (VMOSTORE after VMO, before the ledger's gate: T305 B) and its allocator-leaf amendment (PALLOC after HEAP, before ENTROPY: T271); the kernel's masks and the INVARIANTS table rely on it
    for (i, &c) in Class::ALL.iter().enumerate() {
        assert_eq!(c as usize, i + 1, "{c:?}");
    }
}

#[test]
fn a_held_stack_knows_when_it_is_empty() {
    // (KT10: the mutant "is_empty gives true" survived the first mutation run)
    let mut h = Held::new();
    assert!(h.is_empty());
    assert_eq!(h.len(), 0);
    h.push(Class::As, 0);
    assert!(!h.is_empty());
    assert_eq!(h.len(), 1);
    h.pop(Class::As, 0);
    assert!(h.is_empty());
}

#[test]
fn address_spaces_may_be_taken_ascending_two_at_a_time() {
    // (a call that names a process takes its own and the target's, ascending by process id; no call takes every process's: T335)
    let mut h = Held::new();
    for pid in 1..=2u32 {
        h.check(Class::As, pid).unwrap();
        h.push(Class::As, pid);
    }
    assert!(h.check(Class::As, 3).is_err(), "a third");
    let h = held_with(&[(Class::As, 5)]);
    assert!(h.check(Class::As, 4).is_err(), "descending");
    assert!(
        h.check(Class::Vmo, 0).is_ok(),
        "the memory locks come after"
    );
    let h = held_with(&[(Class::Vmo, 0)]);
    assert!(
        h.check(Class::As, 1).is_err(),
        "AS before the memory locks, never after"
    );
}

#[test]
fn the_iommu_lock_sits_between_the_kernel_stacks_and_the_frames() {
    // IOMMU-SPEC 11.1: the fault interrupt holds OBJ and takes IOMMU; a map takes table frames (FRAME, HEAP) under it; nothing
    // under it takes VMO, JOB, an AS lock or OBJ; never two
    let h = held_with(&[(Class::Obj0, 0), (Class::Iommu, 0)]);
    for c in [Class::Frame, Class::Heap, Class::Entropy, Class::Uart] {
        assert!(h.check(c, 0).is_ok(), "{c:?} under IOMMU");
    }
    for c in [
        Class::As,
        Class::Vmo,
        Class::Job,
        Class::Tt,
        Class::Rq,
        Class::Kstack,
    ] {
        assert!(h.check(c, 0).is_err(), "{c:?} under IOMMU");
    }
    assert!(h.check(Class::Iommu, 1).is_err(), "never two");
    let h = held_with(&[(Class::Vmo, 0), (Class::Job, 0), (Class::Kstack, 0)]);
    assert!(h.check(Class::Iommu, 0).is_ok());
    let h = held_with(&[(Class::Frame, 0)]);
    assert!(h.check(Class::Iommu, 0).is_err(), "FRAME then IOMMU");
}

#[test]
fn two_vmo_families_are_never_held_at_once() {
    // KERNEL-V1-SPEC 4.3 and SCHED-SMP-SPEC 3.3 as amended 2026-11-30 (T305 B): `VMO` is one instance per family (the family's tag), and no
    // hart holds two: neither a greater instance nor a smaller one, and not the same one again
    assert!(!Class::Vmo.allows_two());
    for held in [1u32, 7, 0xfff_ffff] {
        let h = held_with(&[(Class::Vmo, held)]);
        for taking in [0u32, 1, held.wrapping_sub(1), held, held + 1, u32::MAX] {
            assert!(
                h.check(Class::Vmo, taking).is_err(),
                "family {held} held, family {taking} taken"
            );
        }
    }
    // (and under the address spaces, as a fault and a call take it)
    let h = held_with(&[(Class::As, 1), (Class::As, 2), (Class::Vmo, 5)]);
    assert!(h.check(Class::Vmo, 6).is_err());
}

#[test]
fn the_store_lock_is_after_a_family_and_before_the_ledger() {
    // VMOSTORE: alone, or inside a family's lock; never a family inside it, never after the ledger's gate or FRAME
    assert!(Class::Vmo < Class::VmoStore && Class::VmoStore < Class::Job);
    assert!(held_with(&[]).check(Class::VmoStore, 0).is_ok());
    assert!(held_with(&[(Class::Vmo, 3)])
        .check(Class::VmoStore, 0)
        .is_ok());
    assert!(held_with(&[(Class::VmoStore, 0)])
        .check(Class::Vmo, 3)
        .is_err());
    assert!(held_with(&[(Class::VmoStore, 0)])
        .check(Class::VmoStore, 0)
        .is_err());
    assert!(held_with(&[(Class::Job, 0)])
        .check(Class::VmoStore, 0)
        .is_err());
    assert!(held_with(&[(Class::Frame, 0)])
        .check(Class::VmoStore, 0)
        .is_err());
    // a family's section: the family, then the ledger and the frames, then the store (after they are let go)
    let mut h = held_with(&[
        (Class::As, 1),
        (Class::Vmo, 9),
        (Class::Job, 0),
        (Class::Frame, 0),
    ]);
    h.pop(Class::Frame, 0);
    h.pop(Class::Job, 0);
    assert!(h.check(Class::VmoStore, 0).is_ok());
}

#[test]
fn two_futex_buckets_are_held_in_ascending_order_for_a_requeue() {
    // OF4: `futex_requeue` takes the lower bucket, then the higher; never the same bucket twice, never the higher first, never a third
    let h = held_with(&[(Class::Futex, 5)]);
    assert!(h.check(Class::Futex, 6).is_ok(), "ascending");
    assert!(h.check(Class::Futex, 63).is_ok());
    assert!(h.check(Class::Futex, 5).is_err(), "the same bucket again");
    assert!(h.check(Class::Futex, 4).is_err(), "descending");
    let h = held_with(&[(Class::Futex, 5), (Class::Futex, 9)]);
    assert!(h.check(Class::Futex, 10).is_err(), "a third bucket");
    // and the class's neighbours are as before: AS before it, VMO and PI after
    assert!(h.check(Class::Vmo, 0).is_ok() && h.check(Class::Pi, 0).is_ok());
    let h = held_with(&[(Class::Futex, 5)]);
    assert!(h.check(Class::As, 0).is_err());
}

/// T335 check 1 (written by ASC2, enabled by ASC5): a hart holds at most two `AS` locks, the lower process id first (SCHED-SMP-SPEC amendment of
/// 2026-12-04 (a)). `Class::As`'s `most_at_once` is 2 and `MAX_HELD` is the sum over `Class::ALL` (ASC5: no call takes every space).
#[test]
fn a_third_address_space_is_refused() {
    let h = held_with(&[(Class::As, 3), (Class::As, 7)]);
    assert!(h.check(Class::As, 9).is_err(), "a third AS lock");
    let h = held_with(&[(Class::As, 7)]);
    assert!(h.check(Class::As, 3).is_err(), "AS 7 then AS 3: descending");
    assert_eq!(
        MAX_HELD,
        Class::ALL.iter().map(|c| c.most_at_once()).sum::<usize>() + 1,
        "the held stack is the sum of the classes' limits, and the kernel's table"
    );
}

// ---- OSP2: the classes of SCHED-SMP-SPEC's amendment of 2026-12-04 (b), as OD316 revised them (no `OBJ0` class is built: the old global
// `OBJ` stays as instance 0, first in the order, `Class::Obj0`, until OSP5 and OSP7 remove it) ----

#[test]
fn the_old_global_object_lock_is_first_and_the_new_classes_follow_it() {
    // OD316: `Obj0` is first in the order (it is held when a creating call needs a slot, and the new classes are taken under it), reentrant
    // as before, never two
    assert!(Class::Obj0 < Class::Collector && Class::Collector < Class::Ht);
    assert!(Class::Obj0.reentrant() && !Class::Obj0.allows_two());
    for c in [
        Class::Collector,
        Class::Ht,
        Class::Obj,
        Class::Portq,
        Class::Timerq,
        Class::SlotGrow,
    ] {
        assert!(!c.reentrant(), "{c:?} is not reentrant");
        assert!(
            held_with(&[(Class::Obj0, 0)]).check(c, 1).is_ok(),
            "{c:?} under OBJ0"
        );
        assert!(
            held_with(&[(c, 1)]).check(Class::Obj0, 0).is_err(),
            "OBJ0 under {c:?}"
        );
    }
}

#[test]
fn two_handle_tables_are_held_ascending_by_process_id() {
    // a call that moves handles between two tables (a process_start's, a channel's transfer into another process): the lower process id first
    assert!(Class::Ht.allows_two() && Class::Ht.most_at_once() == 2);
    let h = held_with(&[(Class::Ht, 3)]);
    assert!(h.check(Class::Ht, 4).is_ok(), "ascending process id");
    assert!(h.check(Class::Ht, 3).is_err(), "the same table again");
    assert!(h.check(Class::Ht, 2).is_err(), "descending");
    let h = held_with(&[(Class::Ht, 3), (Class::Ht, 9)]);
    assert!(h.check(Class::Ht, 10).is_err(), "a third table");
    // ORG4: the kernel's own table, the last instance, is held beside the two (`process_start` makes an exception room under an address space)
    assert!(
        h.check(Class::Ht, klock::KERNEL_HT_INSTANCE).is_ok(),
        "the kernel's table beside two"
    );
    let h = held_with(&[
        (Class::Ht, 3),
        (Class::Ht, 9),
        (Class::Ht, klock::KERNEL_HT_INSTANCE),
    ]);
    assert!(
        h.check(Class::Ht, klock::KERNEL_HT_INSTANCE).is_err(),
        "the kernel's table twice"
    );
    assert!(
        h.check(Class::Ht, 11).is_err(),
        "a table after the kernel's"
    );
}

#[test]
fn two_objects_are_held_ascending_by_object_id() {
    // the two ends of a pair, an operation on two objects (OSP1's `ObjPair`): the lower `ObjId` first
    assert!(Class::Obj.allows_two() && Class::Obj.most_at_once() == 2);
    let h = held_with(&[(Class::Obj, 17)]);
    assert!(h.check(Class::Obj, 18).is_ok(), "ascending ObjId");
    assert!(h.check(Class::Obj, 17).is_err(), "the same object again");
    assert!(h.check(Class::Obj, 16).is_err(), "descending");
    let h = held_with(&[(Class::Obj, 17), (Class::Obj, 40)]);
    assert!(h.check(Class::Obj, 41).is_err(), "a third object");
}

#[test]
fn a_handle_table_is_never_taken_under_an_object() {
    // "HT is never taken under OBJ": a handle moved out of a message is taken out of the channel under its OBJ, which is let go before the
    // reader's HT is taken
    for ht in [0u32, 1, 99] {
        for obj in [0u32, 1, 99] {
            assert!(
                held_with(&[(Class::Obj, obj)])
                    .check(Class::Ht, ht)
                    .is_err(),
                "HT {ht} under OBJ {obj}"
            );
        }
    }
    // the other way is the lookup's: an insert or a removal in a table, then the object's lock
    assert!(held_with(&[(Class::Ht, 5)]).check(Class::Obj, 1).is_ok());
    assert!(held_with(&[(Class::Ht, 5), (Class::Ht, 6)])
        .check(Class::Obj, 1)
        .is_ok());
}

#[test]
fn a_port_queue_and_a_timer_queue_sit_under_an_object_and_before_the_address_spaces() {
    // "an object's lock may take its ports' PORTQ"; "TIMERQ is taken under a timer object's OBJ to re-key it"; neither takes the other, an
    // object or a table (the timer's expiry lets TIMERQ go before it raises a signal under the timer's OBJ)
    let h = held_with(&[(Class::Ht, 2), (Class::Obj, 8), (Class::Obj, 9)]);
    assert!(h.check(Class::Portq, 4).is_ok(), "PORTQ under two objects");
    assert!(
        h.check(Class::Timerq, 1).is_ok(),
        "TIMERQ under two objects"
    );
    for c in [Class::Portq, Class::Timerq] {
        assert!(!c.allows_two(), "{c:?} never two");
        let h = held_with(&[(c, 1)]);
        assert!(h.check(c, 2).is_err(), "{c:?} twice");
        assert!(h.check(Class::Obj, 1).is_err(), "OBJ under {c:?}");
        assert!(h.check(Class::Ht, 1).is_err(), "HT under {c:?}");
        assert!(h.check(Class::As, 1).is_ok(), "AS under {c:?}");
        assert!(h.check(Class::Heap, 0).is_ok(), "HEAP under {c:?}");
    }
    assert!(held_with(&[(Class::Portq, 1)])
        .check(Class::Timerq, 0)
        .is_ok());
    assert!(held_with(&[(Class::Timerq, 1)])
        .check(Class::Portq, 0)
        .is_err());
    // and AS, the memory locks and the rest stay after them: an address-space lock is never held when an object's is taken
    assert!(held_with(&[(Class::As, 1)]).check(Class::Obj, 1).is_err());
    assert!(held_with(&[(Class::As, 1)]).check(Class::Ht, 1).is_err());
}

#[test]
fn the_slot_growth_lock_and_the_collectors_lock_are_where_their_users_stand() {
    // the collector's lock is taken by the collector thread and by a creating call short of room, from outside every lock but the old
    // global one; the collector's pass takes the tables and the objects under it. The slot table's growth lock is taken by a refill of
    // a per-hart cache from anywhere a creating call may stand (under any object or table lock), and under it only the memory leaves
    let h = held_with(&[(Class::Collector, 0)]);
    for c in [Class::Ht, Class::Obj, Class::Portq, Class::As, Class::Job] {
        assert!(h.check(c, 1).is_ok(), "{c:?} under the collector's lock");
    }
    assert!(h.check(Class::Collector, 0).is_err(), "never two");
    for c in [Class::Ht, Class::Obj, Class::Portq] {
        assert!(
            held_with(&[(c, 1)]).check(Class::Collector, 0).is_err(),
            "the collector's lock under {c:?}"
        );
    }
    let h = held_with(&[
        (Class::Obj0, 0),
        (Class::Ht, 2),
        (Class::Obj, 3),
        (Class::Portq, 1),
        (Class::Job, 0),
    ]);
    assert!(h.check(Class::SlotGrow, 0).is_ok());
    let g = held_with(&[(Class::SlotGrow, 0)]);
    assert!(g.check(Class::SlotGrow, 1).is_err(), "never two");
    for c in [Class::Frame, Class::Heap, Class::Palloc] {
        assert!(g.check(c, 0).is_ok(), "{c:?} under SLOTGROW");
    }
    for c in [
        Class::Obj,
        Class::Ht,
        Class::Job,
        Class::Iommu,
        Class::Kstack,
    ] {
        assert!(g.check(c, 1).is_err(), "{c:?} under SLOTGROW");
    }
}

// ---- OSP5: the shared list of free object slots is a leaf after every other class ----

#[test]
fn the_slot_list_is_a_leaf_taken_under_anything_and_nothing_under_it() {
    // a cache's refill or drain takes it from wherever a creating or destroying call stands, the growth lock and the memory leaves included
    assert_eq!(Class::SlotList as usize, 30);
    assert_eq!(
        *Class::ALL.last().unwrap(),
        Class::SlotList,
        "the last class"
    );
    for &c in &Class::ALL {
        if c == Class::SlotList {
            continue;
        }
        assert!(
            held_with(&[(c, 1)]).check(Class::SlotList, 0).is_ok(),
            "SLOTLIST under {c:?}"
        );
        assert!(
            held_with(&[(Class::SlotList, 0)]).check(c, 1).is_err(),
            "{c:?} under SLOTLIST"
        );
    }
    let h = held_with(&[(Class::SlotGrow, 0), (Class::Heap, 0)]);
    assert!(
        h.check(Class::SlotList, 0).is_ok(),
        "under SLOTGROW and HEAP"
    );
    assert!(!Class::SlotList.allows_two() && !Class::SlotList.reentrant());
    assert!(held_with(&[(Class::SlotList, 0)])
        .check(Class::SlotList, 1)
        .is_err());
}

// ---- OSP2: a pin (an epoch read section) is held like a lock for one rule: no switch point inside it ----

#[test]
fn a_pin_is_in_no_order_and_nests() {
    // it is not a lock: it is taken under any lock and any lock is taken under it
    let mut h = held_with(&[(Class::Heap, 0), (Class::Uart, 0)]);
    h.pin();
    assert_eq!(h.pins(), 1);
    h.pin();
    assert_eq!(h.pins(), 2, "it nests");
    for &c in &Class::ALL {
        assert_eq!(
            h.check(c, 1).is_ok(),
            held_with(&[(Class::Heap, 0), (Class::Uart, 0)])
                .check(c, 1)
                .is_ok(),
            "{c:?}: a pin changes no answer of the order"
        );
    }
    h.unpin();
    h.unpin();
    assert_eq!(h.pins(), 0);
    assert_eq!(h.len(), 2, "a pin takes no place on the stack");
}

#[test]
fn a_switch_point_inside_a_pin_is_refused() {
    let mut h = held_with(&[(Class::Ht, 1)]);
    assert!(h.check_switch_point().is_ok(), "no pin");
    h.pin();
    assert!(h.check_switch_point().is_err(), "a pin");
    h.pin();
    h.unpin();
    assert!(h.check_switch_point().is_err(), "one pin of two is left");
    h.unpin();
    assert!(h.check_switch_point().is_ok(), "unpinned");
}

#[test]
#[should_panic(expected = "epoch read section")]
fn a_switch_point_inside_a_pin_panics_in_every_build() {
    // `irq::window()`, `schedule()` and `bkl::release_all` call this; it is not a `debug_assert`
    let mut h = Held::new();
    h.pin();
    h.switch_point("irq::window");
}

#[test]
fn a_switch_point_outside_a_pin_is_quiet() {
    let h = held_with(&[(Class::Obj0, 0), (Class::Heap, 0)]);
    h.switch_point("schedule");
}

#[test]
#[should_panic(expected = "not pinned")]
fn an_unpin_without_a_pin_is_a_bug() {
    let mut h = Held::new();
    h.unpin();
}

/// OSP7 (OD325): the interrupt controller's route table is a lock per hardware unit. A device-domain call takes it under the caller's handle table
/// (and the old global lock, where its section still is); under it, the objects a vector's grant or notice reaches, the ledger, the IOMMU and the memory
/// leaves. A device interrupt takes it alone, and lets it go before the interrupt object's lock: so it is never taken under an object.
#[test]
fn the_route_table_lock_is_after_the_tables_and_before_the_objects() {
    let h = held_with(&[(Class::Obj0, 0), (Class::Ht, 3)]);
    assert!(
        h.check(Class::Aia, 0).is_ok(),
        "the route table under a handle table"
    );
    let r = held_with(&[(Class::Aia, 0)]);
    for c in [
        Class::Obj,
        Class::Job,
        Class::Iommu,
        Class::Frame,
        Class::Heap,
    ] {
        assert!(r.check(c, 1).is_ok(), "{c:?} under the route table");
    }
    assert!(r.check(Class::Aia, 0).is_err(), "never two");
    for c in [Class::Obj, Class::Portq, Class::Timerq, Class::Job] {
        assert!(
            held_with(&[(c, 1)]).check(Class::Aia, 0).is_err(),
            "the route table under {c:?}"
        );
    }
    assert!(!Class::Aia.reentrant() && !Class::Aia.allows_two());
}

/// ODV2 (OD325, SCHED-SMP-SPEC amendment of 2026-12-08 (i)): `IRQSRC`, a lock per wired or kernel-owned source, is taken after `AIA` (a writer of a route takes `AIA`
/// and then the source's lock) and before the objects (a taker holds no `OBJ`, and nothing takes `AIA` under it); never two (`evacuate` takes each in turn).
#[test]
fn the_source_lock_is_after_the_route_table_and_before_the_objects() {
    assert!(Class::Aia < Class::IrqSrc && Class::IrqSrc < Class::Obj);
    assert!(!Class::IrqSrc.allows_two() && !Class::IrqSrc.reentrant());
    let r = held_with(&[(Class::Obj0, 0), (Class::Ht, 3), (Class::Aia, 0)]);
    assert!(
        r.check(Class::IrqSrc, 4).is_ok(),
        "a source under the route table"
    );
    assert!(
        held_with(&[]).check(Class::IrqSrc, 4).is_ok(),
        "alone, as the interrupt path takes it"
    );
    let s = held_with(&[(Class::IrqSrc, 4)]);
    for c in [
        Class::Obj,
        Class::Iommu,
        Class::Frame,
        Class::Heap,
        Class::Uart,
    ] {
        assert!(s.check(c, 1).is_ok(), "{c:?} under a source's lock");
    }
    assert!(
        s.check(Class::Aia, 0).is_err(),
        "nothing takes AIA under a source's lock"
    );
    assert!(s.check(Class::IrqSrc, 5).is_err(), "never two");
    assert!(
        s.check(Class::IrqSrc, 3).is_err(),
        "never two, whatever the instance"
    );
    for c in [Class::Obj, Class::Portq, Class::Iommu] {
        assert!(
            held_with(&[(c, 1)]).check(Class::IrqSrc, 4).is_err(),
            "a source's lock under {c:?}"
        );
    }
}

// ---- TTB3 (OD335, SCHED-SMP-SPEC amendment of 2026-12-08 (i)): THREAD, one instance per user thread, after HT and before AIA and OBJ, never two ----

#[test]
fn the_thread_lock_sits_between_the_handle_tables_and_the_interrupt_routes() {
    assert!(Class::Ht < Class::Thread && Class::Thread < Class::Aia && Class::Thread < Class::Obj);
    assert!(!Class::Thread.allows_two() && !Class::Thread.reentrant());
    // under THREAD: the thread object's OBJ (SUSPENDED), the ledger's job lock, RQ (`is_blocked`), the heap (a freed `FBox`)
    let h = held_with(&[(Class::Obj0, 0), (Class::Ht, 3), (Class::Thread, 7)]);
    for c in [
        Class::Aia,
        Class::Obj,
        Class::Job,
        Class::Rq,
        Class::Heap,
        Class::Uart,
    ] {
        assert!(h.check(c, 0).is_ok(), "{c:?} under THREAD");
    }
    // nothing before it: not HT (a room is built with THREAD let go), not another thread's lock, not itself
    for (c, i) in [
        (Class::Ht, 9),
        (Class::Collector, 0),
        (Class::Thread, 8),
        (Class::Thread, 6),
        (Class::Thread, 7),
    ] {
        assert!(h.check(c, i).is_err(), "{c:?} {i} under THREAD");
    }
    // and THREAD is taken under none of the classes after it
    for &c in &Class::ALL {
        if c > Class::Thread {
            assert!(
                held_with(&[(c, 1)]).check(Class::Thread, 1).is_err(),
                "THREAD under {c:?}"
            );
        }
    }
}

/// ODV4 (OD335, SCHED-SMP-SPEC amendment of 2026-12-08 (i)): `IODOM`, a lock per device domain, after `KSTACK` and before `IOMMU`: a domain's step submits
/// under it (`IODOM` then `IOMMU`) and takes table frames; a vector's grant, move and revoke take it under `AIA`; the fault interrupt takes it after `IOMMU` is let
/// go. Nothing takes `OBJ`, `AIA`, an `AS` lock or `VMO` under it; never two.
#[test]
fn the_domain_lock_sits_between_the_kernel_stacks_and_the_unit() {
    assert!(Class::Kstack < Class::Iodom && Class::Iodom < Class::Iommu);
    assert!(!Class::Iodom.allows_two() && !Class::Iodom.reentrant());
    let a = held_with(&[(Class::Aia, 0)]);
    assert!(
        a.check(Class::Iodom, 5).is_ok(),
        "a vector's step under the route table"
    );
    let d = held_with(&[(Class::Aia, 0), (Class::Iodom, 5)]);
    for c in [
        Class::Iommu,
        Class::Frame,
        Class::Heap,
        Class::Palloc,
        Class::SlotList,
    ] {
        assert!(d.check(c, 0).is_ok(), "{c:?} under a domain's lock");
    }
    for c in [
        Class::Obj,
        Class::Aia,
        Class::As,
        Class::Vmo,
        Class::Job,
        Class::Kstack,
    ] {
        assert!(d.check(c, 1).is_err(), "{c:?} under a domain's lock");
    }
    assert!(d.check(Class::Iodom, 6).is_err(), "never two");
    assert!(
        d.check(Class::Iodom, 4).is_err(),
        "never two, whatever the instance"
    );
    assert!(
        held_with(&[(Class::Iommu, 0)])
            .check(Class::Iodom, 5)
            .is_err(),
        "the unit, then a domain: the order inverted"
    );
    assert!(
        held_with(&[(Class::Obj, 3)]).check(Class::Iodom, 5).is_ok(),
        "a burial's step under the object's lock"
    );
}
