//! FA1: `FMap` with owned keys (`FVec<u8>`) against `BTreeMap` (the oracle), looked up by the borrowed form (`&[u8]`) as `BTreeMap` does, over a random
//! mix of inserts, lookups, removals, in-place rekeys and range walks.
use falloc::{FMap, FSet, FVec};
use std::collections::BTreeMap;

struct Rng(u64);
impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        self.0.wrapping_mul(0x2545_f491_4f6c_dd1d)
    }
}

/// Names of 1 to 6 bytes from a small alphabet, so keys collide, share prefixes and sit next to each other.
fn name(r: &mut Rng) -> Vec<u8> {
    let len = 1 + (r.next() % 6) as usize;
    (0..len).map(|_| b'a' + (r.next() % 4) as u8).collect()
}

fn owned(b: &[u8]) -> FVec<u8> {
    FVec::try_from_slice(b).unwrap()
}

#[test]
fn it_behaves_as_a_btreemap_with_borrowed_lookups() {
    let mut r = Rng(0x9e37_79b9_7f4a_7c15);
    let mut m: FMap<FVec<u8>, u64> = FMap::new();
    let mut o: BTreeMap<Vec<u8>, u64> = BTreeMap::new();
    for step in 0..20_000u64 {
        let k = name(&mut r);
        match r.next() % 8 {
            0..=2 => {
                assert_eq!(m.try_insert(owned(&k), step).unwrap(), o.insert(k, step));
            }
            3 => {
                // (lookups by the borrowed form: `&[u8]`, no `FVec` made)
                assert_eq!(m.get(&k[..]), o.get(&k));
                assert_eq!(m.contains_key(&k[..]), o.contains_key(&k));
            }
            4 => {
                if let (Some(a), Some(b)) = (m.get_mut(&k[..]), o.get_mut(&k)) {
                    *a += 1;
                    *b += 1;
                }
            }
            5 | 6 => assert_eq!(m.remove(&k[..]), o.remove(&k)),
            _ => {
                // (a window of the map in key order)
                let (lo, hi) = (owned(&k), owned(&name(&mut r)));
                let want: Vec<(Vec<u8>, u64)> = if lo <= hi {
                    o.range(lo.to_vec()..hi.to_vec())
                        .map(|(k, v)| (k.clone(), *v))
                        .collect()
                } else {
                    Vec::new()
                };
                let got: Vec<(Vec<u8>, u64)> = if lo <= hi {
                    m.range(lo..hi).map(|(k, v)| (k.to_vec(), *v)).collect()
                } else {
                    Vec::new()
                };
                assert_eq!(got, want);
            }
        }
        assert_eq!(m.len(), o.len());
    }
    let got: Vec<(Vec<u8>, u64)> = m.iter().map(|(k, v)| (k.to_vec(), *v)).collect();
    let want: Vec<(Vec<u8>, u64)> = o.iter().map(|(k, v)| (k.clone(), *v)).collect();
    assert_eq!(got, want);
    assert_eq!(
        m.keys().next_back().map(|k| k.to_vec()),
        o.keys().next_back().cloned()
    );
}

#[test]
fn rekey_by_borrowed_form_keeps_the_order() {
    let mut m: FMap<FVec<u8>, u8> = FMap::new();
    for (i, k) in [&b"a"[..], b"c", b"e"].iter().enumerate() {
        m.try_insert(owned(k), i as u8).unwrap();
    }
    assert!(m.rekey(&b"c"[..], owned(b"d")), "inside its gap");
    assert!(!m.rekey(&b"d"[..], owned(b"f")), "past its neighbour");
    assert!(!m.rekey(&b"zz"[..], owned(b"b")), "absent");
    assert_eq!(m.get(&b"d"[..]), Some(&1));
    assert_eq!(m.get(&b"c"[..]), None);
}

#[test]
fn a_set_of_owned_names() {
    let mut s: FSet<FVec<u8>> = FSet::new();
    assert!(s.try_insert(owned(b"x")).unwrap());
    assert!(!s.try_insert(owned(b"x")).unwrap());
    assert!(s.contains(&b"x"[..]));
    assert!(s.remove(&b"x"[..]));
    assert!(s.is_empty());
}

#[test]
fn map_index_by_borrowed_form() {
    let mut m: FMap<FVec<u8>, u8> = FMap::new();
    m.try_insert(owned(b"k"), 7).unwrap();
    assert_eq!(m[&b"k"[..]], 7);
}

/// `FString` keys look up by `&str`.
#[test]
fn string_keys_look_up_by_str() {
    let mut m: FMap<falloc::FString, u8> = FMap::new();
    m.try_insert(falloc::FString::try_from_str("name").unwrap(), 1)
        .unwrap();
    assert_eq!(m.get("name"), Some(&1));
    assert_eq!(m.get("other"), None);
}
