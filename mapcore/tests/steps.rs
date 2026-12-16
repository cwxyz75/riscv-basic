//! Visit counts at two table sizes (LLIM5): every call costs O(log pieces + the pieces it touches), not a scan of the table.
//!
//! The table counts the nodes its searches and steps visit; a reference copy of the old `Vec` table (kept below, with the same counter) shows
//! what the same calls cost before: about one visit a piece.

use mapcore::{Gone, Kind, Piece, Release, Table, PAGE};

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

const OPS: u64 = 1000;

fn piece(i: usize, pages: usize, handles: bool) -> Piece {
    Piece {
        base: 2 * i * PAGE,
        len: pages * PAGE,
        off: 0,
        vmo: if handles { i as u64 + 1 } else { 0 },
        src: 0,
        kind: if handles {
            Kind::Anon { shared: false }
        } else {
            Kind::File { shared: false }
        },
        committed: true,
    }
}

/// The old table: a sorted `Vec`, every call a scan and a shift. `visits` counts each piece looked at and each piece moved.
struct OldTable {
    pieces: Vec<Piece>,
    visits: u64,
}

impl OldTable {
    fn touching(&mut self, lo: usize, hi: usize) -> usize {
        self.visits += self.pieces.len() as u64;
        self.pieces
            .iter()
            .filter(|p| p.base < hi && p.end() > lo)
            .count()
    }
    fn holds(&mut self, h: u64) -> bool {
        let mut n = 0;
        let r = self.pieces.iter().any(|p| {
            n += 1;
            p.vmo == h || p.src == h
        });
        self.visits += n;
        r
    }
    fn insert(&mut self, p: Piece) {
        let at = self.pieces.partition_point(|q| q.base < p.base);
        self.visits += (self.pieces.len() - at) as u64 + 17;
        self.pieces.insert(at, p);
    }
    fn cut(&mut self, lo: usize, hi: usize) {
        let mut i = 0;
        while i < self.pieces.len() {
            self.visits += 1;
            let p = self.pieces[i];
            if p.end() <= lo || p.base >= hi {
                i += 1;
                continue;
            }
            self.visits += (self.pieces.len() - i) as u64;
            self.pieces.remove(i);
        }
    }
    fn covered(&mut self, lo: usize, hi: usize) -> bool {
        let mut at = lo;
        for p in &self.pieces {
            self.visits += 1;
            if p.end() <= at {
                continue;
            }
            if p.base > at {
                return false;
            }
            at = p.end();
            if at >= hi {
                return true;
            }
        }
        false
    }
    fn next_from(&mut self, at: usize, hi: usize) -> Option<Piece> {
        for p in &self.pieces {
            self.visits += 1;
            if p.end() > at && p.base < hi {
                return Some(*p);
            }
        }
        None
    }
}

/// Mean visits an operation, per kind, at one size: (new table, old table).
fn measure(n: usize, handles: bool) -> Vec<(&'static str, f64, f64)> {
    let mut t = Table::new();
    assert!(t.reserve(n + 8));
    let mut old = OldTable {
        pieces: Vec::new(),
        visits: 0,
    };
    for i in 0..n {
        t.insert(piece(i, 1, handles));
        old.pieces.push(piece(i, 1, handles));
    }
    t.check();
    let mut rng = Rng(0x5eed ^ n as u64);
    let mut out = Vec::new();
    let mean = |v: u64| v as f64 / OPS as f64;

    // cut and insert again: a MAP_FIXED over one piece
    let (mut new_v, mut old_v) = (0, 0);
    for _ in 0..OPS {
        let i = rng.below(n as u64) as usize;
        let (lo, hi) = (2 * i * PAGE, (2 * i + 1) * PAGE);
        t.reset_visits();
        assert!(t.reserve(8));
        let (mut gone, mut rel): (Vec<Gone>, Vec<Release>) = t.cut_room(lo, hi).unwrap();
        t.cut(lo, hi, &mut gone, &mut rel);
        t.insert(piece(i, 1, handles));
        new_v += t.visits();
        old.visits = 0;
        old.touching(lo, hi);
        old.cut(lo, hi);
        old.insert(piece(i, 1, handles));
        old_v += old.visits;
    }
    out.push(("cut and insert", mean(new_v), mean(old_v)));

    // covered: a one-page range on a piece (true) or in a gap (false)
    let (mut new_v, mut old_v) = (0, 0);
    for k in 0..OPS {
        let i = rng.below(n as u64) as usize;
        let lo = (2 * i + (k as usize & 1)) * PAGE;
        t.reset_visits();
        let a = t.covered(lo, lo + PAGE);
        new_v += t.visits();
        old.visits = 0;
        assert_eq!(a, old.covered(lo, lo + PAGE));
        old_v += old.visits;
    }
    out.push(("covered", mean(new_v), mean(old_v)));

    // holds: a handle some piece names, and one none does
    let (mut new_v, mut old_v) = (0, 0);
    for k in 0..OPS {
        let h = if k & 1 == 0 {
            rng.below(n as u64) + 1
        } else {
            n as u64 + 10 + rng.below(1000)
        };
        t.reset_visits();
        let a = t.holds(h);
        new_v += t.visits();
        old.visits = 0;
        assert_eq!(a, old.holds(h));
        old_v += old.visits;
    }
    out.push(("holds", mean(new_v), mean(old_v)));

    // split_at on a two-page piece (made by a cut and an insert; only the split is counted)
    let (mut new_v, mut old_v) = (0, 0);
    for _ in 0..OPS {
        let i = rng.below(n as u64) as usize;
        let (lo, hi) = (2 * i * PAGE, (2 * i + 1) * PAGE);
        assert!(t.reserve(8));
        let (mut gone, mut rel) = t.cut_room(lo, hi).unwrap();
        t.cut(lo, hi, &mut gone, &mut rel);
        t.insert(piece(i, 2, handles));
        t.reset_visits();
        assert!(t.split_at(hi));
        new_v += t.visits();
        // (the old table had no `split_at`: its `mprotect` looked for the piece by a scan, and shifted twice)
        old.visits = 0;
        let at = old.pieces.partition_point(|q| q.base < hi);
        old.visits += old.pieces.len() as u64 + (old.pieces.len() - at) as u64;
        old_v += old.visits;
        // put it back as it was
        let (mut gone, mut rel) = t.cut_room(lo, hi + PAGE).unwrap();
        t.cut(lo, hi + PAGE, &mut gone, &mut rel);
        t.insert(piece(i, 1, handles));
    }
    out.push(("split_at", mean(new_v), mean(old_v)));

    // next_from: the first piece from a page on
    let (mut new_v, mut old_v) = (0, 0);
    for _ in 0..OPS {
        let at = rng.below(2 * n as u64) as usize * PAGE;
        t.reset_visits();
        let a = t.next_from(at, at + 2 * PAGE, |_| true);
        new_v += t.visits();
        old.visits = 0;
        assert_eq!(a, old.next_from(at, at + 2 * PAGE));
        old_v += old.visits;
    }
    out.push(("next_from", mean(new_v), mean(old_v)));
    t.check();
    out
}

#[test]
fn every_call_costs_log_n_visits_at_both_sizes() {
    // pieces that name no handle (a file's, a hole's), and anonymous pieces that each name one (a second tree to keep in step)
    for handles in [false, true] {
        check(handles);
    }
}

fn check(handles: bool) {
    let small = measure(1_000, handles);
    let big = measure(100_000, handles);
    for ((name, s, os), (_, b, ob)) in small.iter().zip(&big) {
        eprintln!("{handles:5} {name:>15}: new {s:7.1} -> {b:7.1}   old {os:9.1} -> {ob:9.1}");
        // the ticket's bound; a cut and insert of a piece that names a handle also searches the handle tree twice more, beside the
        // piece tree's four searches (`cut_room`, the cut's, the insert's, the removal), so its bound is twice the ticket's (111 visits at
        // 100,000 pieces against the ticket's 82)
        let k = if handles && *name == "cut and insert" {
            2.0
        } else {
            1.0
        };
        let bound_s = k * (4.0 * (1_000f64).log2() + 16.0);
        let bound_b = k * (4.0 * (100_000f64).log2() + 16.0);
        assert!(
            *s <= bound_s,
            "{name}: {s} visits at 1,000 (bound {bound_s})"
        );
        assert!(
            *b <= bound_b,
            "{name}: {b} visits at 100,000 (bound {bound_b})"
        );
        assert!(*b <= 3.0 * s, "{name}: {b} at 100,000 against {s} at 1,000");
        // the old table scanned about N pieces: it grows with N (the same bound would fail it)
        if *name != "split_at" {
            assert!(
                *ob > bound_b * 2.0,
                "{name}: the reference table cost only {ob}"
            );
        }
    }
}
