//! FA5 (OD422): the resolver's cache on `falloc`: a `put` that is refused (the N-th allocation fails, and in the persistent mode every one after it) answers
//! `NoMemory` and leaves the cache as it was (the same names, the same answers), a full cache that is refused keeps the entry that was to go, and a lookup
//! allocates nothing.
use dns::{Cache, CACHE_ENTRIES};
use failalloc::sweep_eq;

#[global_allocator]
static A: failalloc::Failing = failalloc::Failing;

const NAMES: [&[u8]; 4] = [b"a.test", b"b.test", b"new.test", b"c.test"];

/// What the cache answers for each name, and how many it holds: the state a refusal must not change.
fn state(c: &Cache) -> (usize, Vec<Option<[u8; 4]>>) {
    (c.len(), NAMES.iter().map(|n| c.peek(n, 1)).collect())
}

fn small() -> Cache {
    let mut c = Cache::new();
    c.put(b"a.test", &[[1, 1, 1, 1]], 100, 0).unwrap();
    c.put(b"b.test", &[[2, 2, 2, 2]], 200, 0).unwrap();
    c
}

#[test]
fn a_cache_put_is_all_or_nothing() {
    // a new name, and one that replaces another
    for (name, addr) in [
        (&b"New.test."[..], [9, 9, 9, 9]),
        (&b"a.test"[..], [7, 7, 7, 7]),
    ] {
        let s = sweep_eq(small, |c| c.put(name, &[addr], 300, 0), state);
        assert!(s.points > 0 && s.refusals > 0, "{s:?}");
        // and the success run has the answer in
        let mut c = small();
        c.put(name, &[addr], 300, 0).unwrap();
        assert_eq!(c.first(name, 1), Some(addr));
    }
}

#[test]
fn a_full_cache_that_is_refused_keeps_the_entry_that_was_to_go() {
    let full = || {
        let mut c = Cache::new();
        for i in 0..CACHE_ENTRIES {
            // (the soonest to expire is "n0": it is the one a put into a full cache gives up)
            c.put(
                format!("n{i}.test").as_bytes(),
                &[[1, 0, 0, 1]],
                100 + i as u32,
                0,
            )
            .unwrap();
        }
        c
    };
    let s = sweep_eq(
        full,
        |c| c.put(b"extra.test", &[[3, 3, 3, 3]], 50, 0),
        |c| (c.len(), c.peek(b"n0.test", 1), c.peek(b"extra.test", 1)),
    );
    assert!(s.refusals > 0, "{s:?}");
    let mut c = full();
    c.put(b"extra.test", &[[3, 3, 3, 3]], 50, 0).unwrap();
    assert_eq!(
        (c.len(), c.peek(b"n0.test", 1), c.peek(b"extra.test", 1)),
        (CACHE_ENTRIES, None, Some([3, 3, 3, 3]))
    );
}

#[test]
fn a_lookup_and_an_expiry_allocate_nothing() {
    let mut c = small();
    // every allocation from now on fails: lookups, and the expiry they do, still answer
    failalloc::start(1);
    failalloc::set_persist(true);
    failalloc::arm();
    let found = c.first(b"A.test.", 50);
    let missing = c.first(b"nope.test", 50);
    let after_expiry = (c.first(b"a.test", 150_000), c.len());
    failalloc::disarm();
    failalloc::set_persist(false);
    assert_eq!(found, Some([1, 1, 1, 1]));
    assert_eq!(missing, None);
    assert_eq!(
        after_expiry,
        (None, 1),
        "a expired (its TTL was 100 s), b stays"
    );
}
