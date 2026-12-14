//! LA1: the lock census's table indexing (`klock::census`): a take lands in the cell of its path, class and column, and nowhere else; a path or a class
//! out of range is dropped.
use klock::census::{cell, entries_cell, Census, PATHS, ROW, WORDS};
use klock::stats::CLASSES;
use klock::Class;

#[test]
fn a_take_lands_in_the_cell_of_its_path_class_and_column() {
    let c = Census::new();
    c.take(11, Class::Collector, false);
    c.take(11, Class::Collector, false);
    c.take(11, Class::Collector, true);
    c.take(11, Class::Heap, false);
    c.take(128, Class::Collector, false);
    c.enter(11);
    c.enter(11);
    assert_eq!(c.takes(11, Class::Collector as usize, false), 2);
    assert_eq!(c.takes(11, Class::Collector as usize, true), 1);
    assert_eq!(c.takes(11, Class::Heap as usize, false), 1);
    assert_eq!(c.takes(11, Class::Heap as usize, true), 0);
    assert_eq!(c.takes(128, Class::Collector as usize, false), 1);
    assert_eq!(c.takes(12, Class::Collector as usize, false), 0);
    assert_eq!(c.entries(11), 2);
    assert_eq!(c.entries(128), 0);
}

#[test]
fn every_cell_has_its_own_word_and_the_table_is_exactly_full() {
    let mut seen = vec![false; WORDS];
    for path in 0..PATHS {
        let e = entries_cell(path).unwrap();
        assert!(!std::mem::replace(&mut seen[e], true), "entries of {path}");
        for class in 1..=CLASSES {
            for refill in [false, true] {
                let i = cell(path, class, refill).unwrap();
                assert!(!std::mem::replace(&mut seen[i], true), "{path} {class}");
            }
        }
    }
    assert!(seen.iter().all(|&s| s), "no word is left over");
    assert_eq!(WORDS, PATHS * ROW);
}

#[test]
fn a_path_or_class_out_of_range_is_dropped() {
    let c = Census::new();
    for &class in &Class::ALL {
        c.take(PATHS, class, false); // the first path past the table
        c.take(4096, class, true);
        c.take(usize::MAX, class, false);
    }
    c.enter(PATHS);
    assert_eq!(cell(3, 0, false), None, "class 0 is no class");
    assert_eq!(cell(3, CLASSES + 1, false), None);
    assert_eq!(cell(PATHS, 1, false), None);
    assert_eq!(entries_cell(PATHS), None);
    // (nothing anywhere was written)
    for path in 0..PATHS {
        assert_eq!(c.entries(path), 0);
        for class in 1..=CLASSES {
            assert_eq!(c.takes(path, class, false) + c.takes(path, class, true), 0);
        }
    }
    assert_eq!(c.takes(PATHS, 1, false), 0);
}
