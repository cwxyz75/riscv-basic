//! The table against a page-by-page reference: random mappings and cuts, then every page, every handle and every release checked.

use mapcore::{Gone, Kind, Piece, Release, Table, PAGE};
use std::collections::{BTreeMap, BTreeSet};

struct Rng(u64);
impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }
    fn below(&mut self, n: u64) -> u64 {
        self.next() % n
    }
}

/// One page of the reference: which handle (or 0), the offset in its VMO in pages, the kind, the source handle.
type Cell = (u64, u64, Kind, u64);

fn expand(t: &Table) -> BTreeMap<usize, Cell> {
    let mut m = BTreeMap::new();
    for p in &t.pieces {
        assert!(p.len > 0 && p.base % PAGE == 0 && p.len % PAGE == 0);
        for i in 0..p.len / PAGE {
            let at = p.base / PAGE + i;
            assert!(
                m.insert(at, (p.vmo, p.off / PAGE as u64 + i as u64, p.kind, p.src))
                    .is_none(),
                "pieces overlap at page {at}"
            );
        }
    }
    m
}

#[test]
fn random_maps_and_cuts_agree_with_a_page_reference() {
    for seed in 1..=200u64 {
        let mut rng = Rng(seed.wrapping_mul(0x9e37_79b9_7f4a_7c15));
        let mut t = Table::new();
        let mut want: BTreeMap<usize, Cell> = BTreeMap::new();
        let mut next_h = 100u64;
        for _ in 0..60 {
            if rng.below(3) != 0 {
                // map: a fresh range of 1..8 pages somewhere in 64 pages, replacing what is there (cut first, as the library does)
                let first = rng.below(56) as usize;
                let n = 1 + rng.below(8) as usize;
                let (lo, hi) = (first * PAGE, (first + n) * PAGE);
                do_cut(&mut t, &mut want, lo, hi);
                let kind = match rng.below(4) {
                    0 => Kind::Anon { shared: false },
                    1 => Kind::Anon { shared: true },
                    2 => Kind::File {
                        shared: rng.below(2) == 0,
                    },
                    _ => Kind::Hole,
                };
                let (vmo, src) = match kind {
                    Kind::Anon { .. } => (next_h, 0),
                    Kind::File { shared: false } if rng.below(2) == 0 => (0, next_h),
                    _ => (0, 0),
                };
                next_h += 1;
                assert!(t.reserve(3));
                t.insert(Piece {
                    base: lo,
                    len: hi - lo,
                    off: 0,
                    vmo,
                    src,
                    kind,
                    committed: true,
                });
                for i in 0..n {
                    want.insert(first + i, (vmo, i as u64, kind, src));
                }
            } else {
                let first = rng.below(60) as usize;
                let n = 1 + rng.below(12) as usize;
                do_cut(&mut t, &mut want, first * PAGE, (first + n) * PAGE);
            }
            assert_eq!(expand(&t), want, "seed {seed}");
        }
    }
}

fn do_cut(t: &mut Table, want: &mut BTreeMap<usize, Cell>, lo: usize, hi: usize) {
    let before = expand(t);
    assert!(t.reserve(2));
    let (mut gone, mut rel): (Vec<Gone>, Vec<Release>) = t.cut_room(lo, hi).unwrap();
    t.cut(lo, hi, &mut gone, &mut rel);
    for p in lo / PAGE..hi / PAGE {
        want.remove(&p);
    }
    let after = expand(t);
    assert_eq!(&after, want);
    // what went is exactly the pages of the range that were there
    let gone_pages: usize = gone.iter().map(|g| g.len as usize / PAGE).sum();
    let had = before.range(lo / PAGE..hi / PAGE).count();
    assert_eq!(gone_pages, had);
    // the handles still held after the cut
    let held: BTreeSet<u64> = after
        .values()
        .flat_map(|c| [c.0, c.3])
        .filter(|h| *h != 0)
        .collect();
    let held_before: BTreeSet<u64> = before
        .values()
        .flat_map(|c| [c.0, c.3])
        .filter(|h| *h != 0)
        .collect();
    let mut closed = BTreeSet::new();
    for r in &rel {
        match *r {
            Release::Close(h) => {
                assert!(!held.contains(&h), "closed a handle still held");
                assert!(closed.insert(h), "closed twice");
            }
            Release::Decommit { vmo, off, len } => {
                assert!(held.contains(&vmo), "decommit of a VMO nothing maps");
                // the range is what the cut took of that VMO
                let ok = before
                    .range(lo / PAGE..hi / PAGE)
                    .any(|(_, c)| c.0 == vmo && c.1 * PAGE as u64 == off);
                assert!(ok && len > 0);
            }
        }
    }
    // the pages given back are exactly those cut from an anonymous VMO another piece still maps
    let mut want_dec: BTreeSet<(u64, u64)> = BTreeSet::new();
    for (_, c) in before.range(lo / PAGE..hi / PAGE) {
        if c.0 != 0 && held.contains(&c.0) {
            want_dec.insert((c.0, c.1));
        }
    }
    let mut got_dec: BTreeSet<(u64, u64)> = BTreeSet::new();
    for r in &rel {
        if let Release::Decommit { vmo, off, len } = *r {
            for k in 0..len / PAGE as u64 {
                got_dec.insert((vmo, off / PAGE as u64 + k));
            }
        }
    }
    assert_eq!(got_dec, want_dec, "what a cut decommits");
    // every handle that was held and is not now was closed
    for h in held_before.difference(&held) {
        assert!(closed.contains(h), "handle {h} leaked");
    }
}

#[test]
fn covered_needs_every_page() {
    let mut t = Table::new();
    let mk = |base, pages: usize| Piece {
        base,
        len: pages * PAGE,
        off: 0,
        vmo: 0,
        src: 0,
        kind: Kind::Hole,
        committed: true,
    };
    t.insert(mk(4 * PAGE, 2));
    t.insert(mk(6 * PAGE, 2));
    t.insert(mk(9 * PAGE, 1));
    assert!(t.covered(4 * PAGE, 8 * PAGE));
    assert!(t.covered(5 * PAGE, 7 * PAGE));
    assert!(!t.covered(4 * PAGE, 9 * PAGE + 1));
    assert!(!t.covered(3 * PAGE, 5 * PAGE));
    assert!(!t.covered(8 * PAGE, 10 * PAGE));
    assert!(t.covered(9 * PAGE, 10 * PAGE));
}

#[test]
fn a_cut_in_the_middle_of_an_anonymous_piece_decommits_and_keeps_the_handle() {
    let mut t = Table::new();
    t.insert(Piece {
        base: 0x10000,
        len: 8 * PAGE,
        off: 0,
        vmo: 7,
        src: 0,
        kind: Kind::Anon { shared: false },
        committed: true,
    });
    assert!(t.reserve(2));
    let (mut g, mut r) = t.cut_room(0x12000, 0x14000).unwrap();
    t.cut(0x12000, 0x14000, &mut g, &mut r);
    assert_eq!(
        r,
        vec![Release::Decommit {
            vmo: 7,
            off: 2 * PAGE as u64,
            len: 2 * PAGE as u64
        }]
    );
    assert_eq!(t.pieces.len(), 2);
    assert_eq!(t.pieces[1].off, 4 * PAGE as u64);
    // the rest goes: the handle is closed, once
    assert!(t.reserve(2));
    let (mut g, mut r) = t.cut_room(0, usize::MAX / 2).unwrap();
    t.cut(0, usize::MAX / 2, &mut g, &mut r);
    assert_eq!(r, vec![Release::Close(7)]);
}

#[test]
fn a_files_pieces_are_never_decommitted() {
    let mut t = Table::new();
    t.insert(Piece {
        base: 0x10000,
        len: 8 * PAGE,
        off: 0,
        vmo: 0,
        src: 9,
        kind: Kind::File { shared: false },
        committed: true,
    });
    assert!(t.reserve(2));
    let (mut g, mut r) = t.cut_room(0x11000, 0x12000).unwrap();
    t.cut(0x11000, 0x12000, &mut g, &mut r);
    assert!(r.is_empty(), "the source handle stays while pieces hold it");
    let (mut g, mut r) = t.cut_room(0, usize::MAX / 2).unwrap();
    t.cut(0, usize::MAX / 2, &mut g, &mut r);
    assert_eq!(r, vec![Release::Close(9)]);
}
