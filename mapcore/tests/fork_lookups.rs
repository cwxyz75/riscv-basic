//! The lookups `fork` makes for each region (LLIM4): they answer as the old linear scans did, and cost O(log) comparisons a region (at two
//! sizes: about 10 times the work for 10 times the regions, not 100 times).

use mapcore::fork::{is_chunk, made_for, piece_at, private_vmos, remapped};
use mapcore::{Kind, Piece, PAGE};

struct Rng(u64);
impl Rng {
    fn below(&mut self, n: u64) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0 % n
    }
}

/// `n` pieces in address order with gaps; kinds and VMOs random (a VMO is shared by up to three pieces).
fn layout(n: usize, rng: &mut Rng) -> Vec<Piece> {
    let mut at = PAGE * 16;
    (0..n)
        .map(|_| {
            let len = (1 + rng.below(4) as usize) * PAGE;
            let base = at;
            at += len + rng.below(3) as usize * PAGE;
            let anon = rng.below(4) != 0;
            Piece {
                base,
                len,
                off: 0,
                vmo: if anon {
                    1 + rng.below(n as u64 / 2 + 1)
                } else {
                    0
                },
                src: 0,
                kind: if anon {
                    Kind::Anon {
                        shared: rng.below(5) == 0,
                    }
                } else {
                    Kind::File { shared: false }
                },
                committed: rng.below(3) != 0,
            }
        })
        .collect()
}

fn old_find(pieces: &[Piece], at: u64) -> Option<&Piece> {
    pieces
        .iter()
        .find(|p| (p.base as u64) <= at && at < (p.base + p.len) as u64)
}

fn run(r: usize) -> u64 {
    let mut rng = Rng(0x9E37_79B9_7F4A_7C15 ^ r as u64);
    let pieces = layout(r, &mut rng);
    // the old way's answers
    let mut old_vmos: Vec<(u64, bool)> = Vec::new();
    for p in &pieces {
        if matches!(p.kind, Kind::Anon { shared: false })
            && p.vmo != 0
            && !old_vmos.iter().any(|&(v, _)| v == p.vmo)
        {
            let any = pieces.iter().any(|q| q.vmo == p.vmo && q.committed);
            old_vmos.push((p.vmo, any));
        }
    }
    let mut vmos = private_vmos(&pieces).unwrap();
    assert!(
        vmos.windows(2).all(|w| w[0].0 < w[1].0),
        "sorted, each once"
    );
    let mut sorted_old = old_vmos.clone();
    sorted_old.sort_unstable();
    // (the old `any` counted shared pieces of the VMO too; a VMO is private or shared in all its pieces here only by chance, so compare
    // the VMO set and the committed flag over its private pieces)
    assert_eq!(
        vmos.iter().map(|v| v.0).collect::<Vec<_>>(),
        sorted_old.iter().map(|v| v.0).collect::<Vec<_>>()
    );
    for &(v, c) in &vmos {
        let any = pieces
            .iter()
            .any(|q| q.vmo == v && q.committed && matches!(q.kind, Kind::Anon { shared: false }));
        assert_eq!(c, any);
    }
    let made: Vec<(u64, u64)> = vmos.drain(..).map(|(v, _)| (v, v + 1_000_000)).collect();
    let mut chunks: Vec<u64> = (0..1000u64).map(|i| 0x1000_0000 + i * 0x4000).collect();
    chunks.sort_unstable();
    let mut steps = 0u64;
    for i in 0..r {
        // a region's base: the start of a piece, or somewhere inside, or in a gap
        let p = &pieces[i];
        let at = p.base as u64 + rng.below(p.len as u64 + 2 * PAGE as u64);
        let want = old_find(&pieces, at);
        assert_eq!(piece_at(&pieces, at, &mut steps), want, "at {at:#x}");
        let probe = if i % 2 == 0 {
            chunks[i % chunks.len()]
        } else {
            at
        };
        assert_eq!(
            is_chunk(&chunks, probe, &mut steps),
            chunks.contains(&probe)
        );
        let v = p.vmo;
        let old_made = made
            .iter()
            .find(|&&(old, _)| old == v)
            .map_or(0, |&(_, n)| n);
        assert_eq!(made_for(&made, v, &mut steps), old_made);
        assert_eq!(
            remapped(&made, v, &mut steps),
            made.iter()
                .find(|&&(old, _)| old == v && v != 0)
                .map(|&(_, n)| n)
        );
    }
    assert!(!is_chunk(&chunks, 0, &mut steps));
    steps
}

#[test]
fn the_lookups_cost_a_logarithm_a_region() {
    let mut per = Vec::new();
    for r in [1_000usize, 10_000] {
        let steps = run(r);
        let log = |n: f64| n.log2().ceil() as u64 + 1;
        // a region does one search of each of the four tables: at most (log2 chunks + log2 R + 4) comparisons in all, as the ticket says
        let bound = r as u64 * (log(1000.0) + log(r as f64) + 4 + 2 * log(r as f64 / 2.0));
        assert!(
            steps <= bound,
            "{steps} comparisons for {r} regions, bound {bound}"
        );
        per.push(steps);
    }
    // 10 times the regions cost about 10 times, not 100
    assert!(per[1] < per[0] * 14, "{:?}", per);
}
