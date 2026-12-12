//! OLF1: the exact backstop with a per-hart stock against an exact counter. Negative control: `fault-backstop-no-drain` (a false refusal).

use kcore::backstop::Backstop;

struct Rng(u64);
impl Rng {
    fn below(&mut self, n: u64) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0 % n
    }
}

/// A refusal only when the exact count is at the limit; no grant the exact counter refuses; the stocks and the live units are what is reserved.
#[test]
fn a_reservation_answers_as_an_exact_counter_does() {
    for seed in 1..400u64 {
        let mut r = Rng(seed.wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1);
        let harts = 1 + r.below(8) as usize;
        let limit = r.below(300);
        let batch = [1u32, 4, 16][r.below(3) as usize];
        let b = Backstop::new(batch, harts);
        let mut live = 0u64;
        for step in 0..3000 {
            let hart = r.below(harts as u64) as usize;
            if r.below(5) < 3 {
                let got = b.reserve(hart, limit);
                assert_eq!(
                    got,
                    live < limit,
                    "seed {seed} step {step}: {live} of {limit}"
                );
                live += u64::from(got);
            } else if live > 0 {
                b.release(hart, limit);
                live -= 1;
            }
            assert!(b.reserved() <= limit, "seed {seed}");
            assert_eq!(b.reserved(), live + b.stocked(), "seed {seed} step {step}");
        }
    }
}

/// The stocks are small beside the limit: at most an eighth of it over all harts (one unit each at the least).
#[test]
fn the_refill_is_capped_by_the_limit() {
    let b = Backstop::new(16, 4);
    assert!(b.reserve(0, 64));
    assert_eq!(b.stocked(), 1, "64 / (8 * 4) = 2 a refill");
}
