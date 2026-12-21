//! FA1: every fallible call of `falloc` under the N-th-allocation-failure sweep (`failalloc::sweep`): each call either succeeds or answers
//! `NoMemory` and leaves the value exactly as it was, whichever of its allocations is refused (and, in the persistent mode, every one after it).
use failalloc::sweep_eq;
use falloc::{
    chunkvec::ChunkVec, fbox::FBox, fmap::FMap, fmap::FSet, try_format, FString, FVec, NoMemory,
};

#[global_allocator]
static A: failalloc::Failing = failalloc::Failing;

fn fvec(xs: &[u8]) -> FVec<u8> {
    // (made with exactly the room it needs, so the next push must grow)
    let mut v = FVec::try_with_capacity(xs.len()).unwrap();
    v.try_extend_from_slice(xs).unwrap();
    v
}

fn contents(v: &FVec<u8>) -> Vec<u8> {
    v.to_vec()
}

#[test]
fn fvec_push_insert_reserve_and_extend() {
    let s = sweep_eq(|| fvec(&[1, 2, 3, 4]), |v| v.try_push(9), contents);
    assert!(s.refusals > 0 && s.points > 0, "{s:?}");
    let s = sweep_eq(|| fvec(&[1, 2, 3, 4]), |v| v.try_insert(1, 9), contents);
    assert!(s.refusals > 0, "{s:?}");
    let s = sweep_eq(|| fvec(&[1, 2, 3, 4]), |v| v.try_reserve(100), contents);
    assert!(s.refusals > 0, "{s:?}");
    let s = sweep_eq(
        || fvec(&[1, 2, 3, 4]),
        |v| v.try_extend_from_slice(&[7; 40]),
        contents,
    );
    assert!(s.refusals > 0, "{s:?}");
    // (an extend from an iterator that grows one element at a time: the elements pushed before a refusal are cut back)
    let s = sweep_eq(
        || fvec(&[1, 2, 3, 4]),
        |v| v.try_extend((0..50u8).filter(|x| x % 2 == 0)),
        contents,
    );
    assert!(s.refusals > 0, "{s:?}");
    // (a call that makes a new value leaves the old one as it was; a refusal is the only failure)
    let s = sweep_eq(
        || fvec(&[1, 2, 3, 4]),
        |v| v.try_clone().map(|c| assert!(c[..] == v[..])),
        contents,
    );
    assert!(s.refusals > 0, "{s:?}");
    let s = sweep_eq(
        || (),
        |_| FVec::try_collect(0..30u8).map(|c| assert_eq!(c.len(), 30)),
        |_| (),
    );
    assert!(s.refusals > 0, "{s:?}");
}

#[test]
fn a_successful_fvec_call_has_its_effect() {
    let mut v = fvec(&[1, 2]);
    v.try_push(3).unwrap();
    v.try_insert(0, 0).unwrap();
    v.try_extend_from_slice(&[4, 5]).unwrap();
    assert_eq!(&v[..], &[0, 1, 2, 3, 4, 5]);
    assert_eq!(v.pop(), Some(5));
    v.truncate(3);
    assert_eq!(&v[..], &[0, 1, 2]);
    assert_eq!(v.remove(1), Some(1));
    assert_eq!(v.swap_remove(0), Some(0));
    assert_eq!(&v[..], &[2]);
    v.clear();
    assert!(v.is_empty());
}

fn fstring(s: &str) -> FString {
    FString::try_from_str(s).unwrap()
}

#[test]
fn fstring_and_try_format() {
    let st = |s: &FString| s.to_string();
    let s = sweep_eq(|| fstring("abc"), |s| s.try_push_str("defghijkl"), st);
    assert!(s.refusals > 0, "{s:?}");
    let s = sweep_eq(|| fstring("abc"), |s| s.try_push('é'), st);
    assert!(s.refusals > 0, "{s:?}");
    // (a formatted write of several pieces: a refusal at any piece leaves the string as it was, not half written)
    let s = sweep_eq(
        || fstring("abc"),
        |s| try_format!(s, "{}-{:04}-{}", "name", 42, "a longer tail than the room"),
        st,
    );
    assert!(s.refusals > 0 && s.points >= 2, "{s:?}");
    let mut out = fstring("x");
    try_format!(&mut out, "{}-{:04}", "ab", 7).unwrap();
    assert_eq!(&*out, "xab-0007");
}

fn map_state(m: &FMap<FVec<u8>, u64>) -> (usize, Vec<(Vec<u8>, u64)>) {
    (m.len(), m.iter().map(|(k, v)| (k.to_vec(), *v)).collect())
}

fn key(i: u32) -> FVec<u8> {
    FVec::try_from_slice(&i.to_be_bytes()).unwrap()
}

fn map_of(n: u32) -> FMap<FVec<u8>, u64> {
    let mut m = FMap::new();
    for i in 0..n {
        m.try_insert(key(i * 2), u64::from(i)).unwrap();
    }
    m
}

#[test]
fn fmap_reserve_and_insert() {
    // (a map with full chunks: the next insert splits one; a larger reserve than the old MAX_RESERVE makes room in as many chunks as it takes)
    let s = sweep_eq(|| map_of(64), |m| m.reserve(3), map_state);
    assert!(s.refusals > 0, "{s:?}");
    let s = sweep_eq(|| map_of(64), |m| m.reserve(9), map_state);
    assert!(s.refusals > 0, "{s:?}");
    // (the key is made before the call: only the map's own allocations are swept. The spares the earlier inserts left are given back first, so that the
    // insert into a full chunk must make the room itself: a spare chunk and a slot of the outer list)
    let bare = || {
        let mut m = map_of(64);
        m.lower_for(0);
        // (the one spare it keeps goes to the first split: odd keys, each into the chunk that holds its neighbours)
        let mut odd = 1;
        while m.has_room(1) && odd < 400 {
            m.insert_reserved(key(odd), 0).unwrap();
            odd += 2;
        }
        assert!(!m.has_room(1), "the map still has room reserved");
        (m, Some(key(33)))
    };
    let s = sweep_eq(
        bare,
        |(m, k)| m.try_insert(k.take().unwrap(), 1).map(|_| ()),
        |(m, _)| map_state(m),
    );
    assert!(s.refusals > 0, "{s:?}");
    let s = sweep_eq(
        || (map_of(0), Some(key(1))),
        |(m, k)| m.try_insert(k.take().unwrap(), 1).map(|_| ()),
        |(m, _)| map_state(m),
    );
    assert!(s.refusals > 0, "{s:?}");
    // (a set, keyed by owned bytes)
    let s = sweep_eq(
        || (),
        |_| {
            let mut set: FSet<FVec<u8>> = FSet::new();
            for i in 0..20u32 {
                set.try_insert(FVec::try_from_slice(&i.to_be_bytes())?)?;
            }
            Ok::<(), NoMemory>(())
        },
        |_| (),
    );
    assert!(s.refusals > 0, "{s:?}");
}

#[test]
fn fmap_reserve_then_inserts_allocate_nothing() {
    let mut m = map_of(64);
    m.reserve(20).unwrap();
    let mut keys = Vec::new();
    for i in 0..20u32 {
        keys.push(FVec::try_from_slice(&(i * 2 + 1).to_be_bytes()).unwrap());
    }
    failalloc::start(1);
    failalloc::arm();
    for (i, k) in keys.into_iter().enumerate() {
        // (the persistent mode is off, and the first allocation fails: an insert that allocated would be the one refused)
        assert_eq!(m.insert_reserved(k, i as u64), Ok(None));
    }
    assert_eq!(
        failalloc::disarm(),
        0,
        "an insert made inside its reserve allocated"
    );
    failalloc::start(0);
    assert_eq!(m.len(), 84);
}

/// A large element, so a few of them cross every level of a `ChunkVec` (a block holds 64).
#[derive(Debug, Clone, PartialEq, Eq)]
struct Big(u64, [u8; 1016]);

fn big(i: u64) -> Big {
    Big(i, [i as u8; 1016])
}

fn cv_state(v: &ChunkVec<Big>) -> Vec<u64> {
    v.iter().map(|b| b.0).collect()
}

fn cv(n: u64) -> ChunkVec<Big> {
    let mut v = ChunkVec::new();
    for i in 0..n {
        v.try_push(big(i)).unwrap();
    }
    v
}

#[test]
fn chunkvec_calls() {
    // (at a head that is full, so the push makes the directory and its first leaf: several allocations)
    let full = u64::try_from(ChunkVec::<Big>::LEAF).unwrap();
    let s = sweep_eq(|| cv(full), |v| v.try_push(big(999)), cv_state);
    assert!(s.refusals > 0 && s.points >= 2, "{s:?}");
    let s = sweep_eq(|| cv(2 * full), |v| v.try_insert(2, big(999)), cv_state);
    assert!(s.refusals > 0, "{s:?}");
    let s = sweep_eq(|| cv(3), |v| v.try_reserve(2 * full as usize), cv_state);
    assert!(s.refusals > 0, "{s:?}");
    let s = sweep_eq(|| cv(3), |v| v.try_extend((0..full + 5).map(big)), cv_state);
    assert!(s.refusals > 0, "{s:?}");
    let s = sweep_eq(
        || cv(full + 2),
        |v| v.try_clone().map(|c| assert_eq!(c.len(), v.len())),
        cv_state,
    );
    assert!(s.refusals > 0, "{s:?}");
    let s = sweep_eq(
        || (),
        |_| ChunkVec::<Big>::try_with_capacity(full as usize + 1).map(|_| ()),
        |_| (),
    );
    assert!(s.refusals > 0, "{s:?}");
}

#[test]
fn fbox() {
    let s = sweep_eq(
        || (),
        |_| FBox::try_new([1u64; 8]).map(|b| assert_eq!(b[7], 1)),
        |_| (),
    );
    assert!(s.refusals > 0, "{s:?}");
    // (the value comes back when the caller asked for it)
    failalloc::start(1);
    failalloc::arm();
    let r = FBox::try_new_or_back([5u64; 8]);
    failalloc::disarm();
    failalloc::start(0);
    assert_eq!(r.err(), Some([5u64; 8]));
}
