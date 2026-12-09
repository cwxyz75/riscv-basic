//! MLK4: the per-hart generator (`rngcore::hart::HartRng`): keyed from a shared pool on its first draw, rekeyed at its bound, and two harts' streams differ.
use rngcore::drbg::Drbg;
use rngcore::hart::{HartRng, REKEY_BYTES};

/// A pool with a take counter: the closure a hart passes to `fill`.
struct Pool {
    d: Drbg,
    takes: u64,
}

impl Pool {
    fn new() -> Pool {
        let mut d = Drbg::new();
        d.reseed(&[7u8; 32]);
        Pool { d, takes: 0 }
    }
    fn key(&mut self, out: &mut [u8; 32]) -> bool {
        self.takes += 1;
        self.d.fill(out)
    }
}

#[test]
fn a_hart_takes_the_pool_once_per_bound_of_output() {
    let mut pool = Pool::new();
    let mut h = HartRng::new();
    let mut b = [0u8; 8];
    // the first draw keys it
    assert!(h.fill(&mut b, |k| pool.key(k)));
    assert_eq!(pool.takes, 1);
    // 8-byte draws up to the bound: no more takes
    let draws = REKEY_BYTES / 8;
    for _ in 1..draws {
        assert!(h.fill(&mut b, |k| pool.key(k)));
    }
    assert_eq!(pool.takes, 1, "{draws} draws of 8 bytes are one take");
    // the next draw passes the bound: a rekey
    assert!(h.fill(&mut b, |k| pool.key(k)));
    assert_eq!(pool.takes, 2);
    assert_eq!(h.keys(), 2);
    assert_eq!(h.since_rekey(), 8, "the count starts again at the rekey");
    // 1,000 placements take it at most once more
    for _ in 0..1000 {
        assert!(h.fill(&mut b, |k| pool.key(k)));
    }
    assert!(pool.takes <= 2 + (8 * 1000) / REKEY_BYTES + 1);
}

#[test]
fn a_request_that_would_pass_the_bound_rekeys_first() {
    let mut pool = Pool::new();
    let mut h = HartRng::new();
    let mut big = vec![0u8; REKEY_BYTES as usize - 4];
    assert!(h.fill(&mut big, |k| pool.key(k)));
    assert_eq!(pool.takes, 1);
    let mut b = [0u8; 8];
    assert!(
        h.fill(&mut b, |k| pool.key(k)),
        "8 more would pass the bound"
    );
    assert_eq!(pool.takes, 2);
    assert_eq!(h.since_rekey(), 8);
}

#[test]
fn two_harts_streams_differ_and_a_rekey_changes_the_stream() {
    let mut pool = Pool::new();
    let (mut a, mut b) = (HartRng::new(), HartRng::new());
    let (mut x, mut y) = ([0u8; 32], [0u8; 32]);
    assert!(a.fill(&mut x, |k| pool.key(k)));
    assert!(b.fill(&mut y, |k| pool.key(k)));
    assert_ne!(x, y, "two harts keyed from the pool give different streams");
    // the same pool state keys the same stream (a deterministic check of the construction): two generators fed the same key bytes agree
    let (mut p, mut q) = (Pool::new(), Pool::new());
    let (mut c, mut d) = (HartRng::new(), HartRng::new());
    let (mut u, mut v) = ([0u8; 32], [0u8; 32]);
    assert!(c.fill(&mut u, |k| p.key(k)));
    assert!(d.fill(&mut v, |k| q.key(k)));
    assert_eq!(u, v);
    // and the stream does not repeat across the rekey
    let mut seen = std::collections::BTreeSet::new();
    let mut w = [0u8; 8];
    for _ in 0..(3 * REKEY_BYTES / 8) {
        assert!(a.fill(&mut w, |k| pool.key(k)));
        assert!(seen.insert(w), "an 8-byte output repeated");
    }
    assert!(a.keys() >= 4);
}

#[test]
fn a_pool_that_cannot_key_it_leaves_the_hart_unkeyed_and_a_long_request_is_refused() {
    let mut h = HartRng::new();
    let mut b = [0u8; 8];
    assert!(!h.fill(&mut b, |_| false), "no key, no output");
    assert_eq!(b, [0u8; 8], "nothing was written");
    assert_eq!(h.keys(), 0);
    let mut pool = Pool::new();
    let mut huge = vec![0u8; rngcore::drbg::MAX_REQUEST + 1];
    assert!(!h.fill(&mut huge, |k| pool.key(k)));
    // a keyed hart whose pool refuses keeps giving output under its old key (the pool cannot go back to unkeyed)
    assert!(h.fill(&mut b, |k| pool.key(k)));
    let mut big = vec![0u8; REKEY_BYTES as usize];
    assert!(h.fill(&mut big, |_| false));
}
