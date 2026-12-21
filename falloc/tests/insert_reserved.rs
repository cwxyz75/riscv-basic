//! FA1: `FMap::insert_reserved` never allocates. An insert that finds no reserved room is a bug in the caller: a debug build says so loudly
//! (`debug_assert!`), and a release build answers `Err(NoMemory)` with the map as it was and the miss counted.
use falloc::{FMap, NoMemory};

#[global_allocator]
static A: failalloc::Failing = failalloc::Failing;

#[test]
#[cfg(not(debug_assertions))]
fn without_a_reserve_it_is_an_error_in_release() {
    let mut m: FMap<u64, u64> = FMap::new();
    assert_eq!(m.insert_reserved(1, 1), Err(NoMemory));
    assert_eq!((m.len(), m.short_inserts()), (0, 1));
    m.reserve(1).unwrap();
    // (a full chunk and the one spare `reserve(1)` made: the first split is the promised one, a later one has no spare and is refused)
    for k in 0..falloc::fmap::CHUNK as u64 {
        m.try_insert(k, k).unwrap();
    }
    let mut refused_at = None;
    for k in 100..200u64 {
        let before = m.len();
        if m.insert_reserved(k, k) == Err(NoMemory) {
            assert_eq!(m.len(), before, "a refused insert changed the map");
            refused_at = Some(k);
            break;
        }
    }
    assert!(refused_at.is_some(), "no insert was ever refused");
    assert_eq!(m.short_inserts(), 2);
}

#[test]
#[cfg(debug_assertions)]
#[should_panic(expected = "without a reserve")]
fn without_a_reserve_it_asserts_in_debug() {
    let mut m: FMap<u64, u64> = FMap::new();
    let _ = m.insert_reserved(1, 1);
}

/// Whatever the build: an insert inside its reserve makes no allocation at all, even when every allocation fails.
#[test]
fn inside_its_reserve_it_allocates_nothing() {
    let mut m: FMap<u64, u64> = FMap::new();
    m.reserve(3).unwrap();
    failalloc::start(1);
    failalloc::set_persist(true);
    failalloc::arm();
    for k in 0..3u64 {
        assert_eq!(m.insert_reserved(k, k), Ok(None));
    }
    assert_eq!(failalloc::disarm(), 0);
    failalloc::set_persist(false);
    failalloc::start(0);
    let _ = NoMemory;
}

/// A reserve for more than `MAX_RESERVE` inserts survives a later `trim` and `reserve(1)`: ten inserts, each splitting a different full chunk,
/// still find their room (the outer list keeps a slot for every spare chunk).
#[test]
fn a_large_reserve_survives_trim_and_a_second_reserve() {
    for between in 0..2 {
        let mut m: FMap<u64, u64> = FMap::new();
        for k in 0..12 * 16u64 {
            m.try_insert(k * 10, k).unwrap();
        }
        // (make the lower chunks full: a split of one is then the next insert into it)
        for c in 0..11u64 {
            for i in 0..8u64 {
                m.try_insert(c * 80 + i * 10 + 1, 0).unwrap();
            }
        }
        m.reserve(10).unwrap();
        if between == 0 {
            m.trim();
        } else {
            m.reserve(1).unwrap();
        }
        for c in 0..10u64 {
            // (one key into each of ten different chunks)
            assert!(m.insert_reserved(c * 80 + 3, 0).is_ok(), "insert {c}");
        }
        assert_eq!(m.short_inserts(), 0);
    }
}
