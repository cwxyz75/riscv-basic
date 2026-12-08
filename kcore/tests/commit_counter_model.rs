//! LGS2 (OD313, OD341): the machine's commit as a per-hart batched counter (`kcore::commit`) against an exact count.
//!
//! The reference is the commit as one number under one lock (the job ledger's before LGS2): a charge of `n` is admitted when `committed + n` is
//! within the limit, a credit takes `n` off, a lowered limit refuses what no longer fits. Random charges, credits, partial charges, forced charges
//! and limit changes, on random harts, in the kernel's batch and in small ones with few cells:
//! - **no charge is admitted that the exact count would refuse**, and **every refusal of the exact count is a refusal here** (the same answer to
//!   every operation);
//! - the exact report (`committed`) is the reference's after every step, and the cheap estimate (`charged`) is never below it nor above the limit
//!   while the limit stands;
//! - the pressure input's room (`input_room`) is unmoved by a fill, a flush or a drain of a cell (transfers), and is off the exact room by at most
//!   what the cells hold otherwise.
//!
//! Negative controls: `fault-commit-no-sum` (a refusal of the estimate answered without summing the per-hart parts) and
//! `fault-commit-lower-no-drain` (a lowered limit that leaves the stock in the cells) must each fail it (`make os-models-ledger`).
mod common;
use common::{Rng, SEEDS};
use kcore::commit::{Commit, HostHarts, BATCH};
use kcore::job::UNLIMITED;

/// The exact count.
struct Exact {
    committed: u64,
    limit: u64,
}

impl Exact {
    fn fits(&self, n: u64) -> bool {
        self.limit == UNLIMITED || self.committed + n <= self.limit
    }
    fn charge(&mut self, n: u64) -> bool {
        let ok = self.fits(n);
        if ok {
            self.committed += n;
        }
        ok
    }
    fn room(&self) -> u64 {
        if self.limit == UNLIMITED {
            UNLIMITED
        } else {
            self.limit.saturating_sub(self.committed)
        }
    }
}

fn run(seed: u64, harts: usize, batch: u64, ops: usize) {
    let mut r = Rng::new(seed);
    let c = Commit::new(Box::new(HostHarts::new(harts)), batch);
    let ram = 50 * batch + r.below(200 * batch);
    c.set_ram(ram);
    let mut x = Exact {
        committed: 0,
        limit: ram,
    };
    for step in 0..ops {
        let hart = r.below(harts as u64) as usize;
        // amounts around the batch: mostly small (the stocked path), sometimes one to three batches
        let n = if r.chance(85) {
            1 + r.below(batch.max(2) - 1)
        } else {
            batch + r.below(3 * batch)
        };
        match r.below(10) {
            0..=4 => {
                // near the limit half the time: the charge that matters
                let n = if r.chance(50) && x.room() != UNLIMITED {
                    x.room()
                        .saturating_sub(r.below(3))
                        .max(1)
                        .min(n.max(x.room()))
                } else {
                    n
                };
                let want = x.charge(n);
                let got = c.charge_on(hart, n).is_ok();
                assert_eq!(
                    got, want,
                    "seed {seed} step {step}: a charge of {n} on hart {hart} with {} committed of {}",
                    x.committed, x.limit
                );
            }
            5..=7 => {
                let n = n.min(x.committed);
                x.committed -= n;
                c.credit_on(hart, n);
            }
            8 => {
                // a partial charge (the heap's top-up): as much as fits
                let k = c.charge_upto(n);
                let want = n.min(x.room());
                assert_eq!(k, want, "seed {seed} step {step}: charge_upto({n})");
                x.committed += k;
            }
            _ => {
                if r.chance(50) {
                    // the limit moves (a swap area attached or killed; usage above a lowered limit is not an error)
                    let delta = r.below(20 * batch);
                    if r.chance(50) {
                        c.add_swap(delta);
                        x.limit = x.limit.saturating_add(delta);
                    } else {
                        let d = delta.min(c.swap_limit());
                        c.remove_swap(d);
                        x.limit -= d;
                    }
                } else {
                    // a forced charge (a stack slot mapped past the commit)
                    let k = r.below(4);
                    c.force(k);
                    x.committed += k;
                }
            }
        }
        assert_eq!(
            c.committed(),
            x.committed,
            "seed {seed} step {step}: the exact report"
        );
        assert!(
            c.charged() >= x.committed,
            "seed {seed}: the estimate is below the count"
        );
        let stock = c.stock();
        assert!(
            stock <= harts as u64 * 3 * batch,
            "seed {seed}: {stock} stocked on {harts} harts"
        );
        if x.committed <= x.limit {
            assert!(
                c.charged() <= x.limit.max(x.committed + stock),
                "seed {seed} step {step}: the estimate passed the limit"
            );
        }
        let (room, _) = c.input_room(|| 0).expect("no move under way");
        if std::env::var("TRACE").is_ok() {
            eprintln!(
                "step {step} hart {hart} n {n}: x {}/{} charged {} stock {stock} room {room}",
                x.committed,
                x.limit,
                c.charged()
            );
        }
        // (the input counts each cell's stock as at its last fill, flush or drain: a merged credit is counted at the cell's next one, a
        // stocked charge at its next one: so the input is off the exact room by at most what the cells hold)
        let exact = x.room();
        let held = harts as u64 * 3 * batch;
        assert!(
            room.saturating_add(stock) >= exact && room <= exact.saturating_add(held),
            "seed {seed} step {step}: input room {room}, exact {exact}, stock {stock}"
        );
    }
}

/// The kernel's batch on four harts, and small batches on two and three harts (every path in a few steps).
#[test]
fn the_counter_answers_as_the_exact_count() {
    for seed in 0..SEEDS {
        run(seed, 4, BATCH, 400);
        run(seed ^ 0x5a5a, 2, 3, 400);
        run(seed ^ 0xa5a5, 3, 2, 400);
    }
}

/// A stock on one hart does not refuse a charge on another that the exact count admits: the refusal of the estimate sums the per-hart parts.
#[test]
fn a_stock_on_another_hart_is_summed_before_a_refusal() {
    let c = Commit::new(Box::new(HostHarts::new(2)), 4);
    c.set_ram(100);
    // hart 0 charges 1 with plenty of room: a batch of 4 goes into its cell
    c.charge_on(0, 1).unwrap();
    assert_eq!((c.committed(), c.charged()), (1, 5));
    // hart 1 asks for the other 99: the estimate (5 + 99) is over, the exact count (1 + 99) is not
    assert!(c.charge_on(1, 99).is_ok(), "the stock on hart 0 was summed");
    assert_eq!((c.committed(), c.charged(), c.stock()), (100, 100, 0));
    assert!(c.charge_on(0, 1).is_err(), "the exact count is full");
}

/// A lowered limit drains the stock: a charge from a cell filled under the old limit is not admitted past the new one.
#[test]
fn a_lowered_limit_takes_the_stock_back() {
    let c = Commit::new(Box::new(HostHarts::new(2)), 8);
    c.set_ram(1000);
    c.add_swap(100);
    c.charge_on(0, 1).unwrap();
    assert_eq!(c.stock(), 8);
    // the swap area dies: the limit falls to the committed page
    c.remove_swap(100);
    c.set_ram(1);
    assert_eq!(c.stock(), 0, "the lowering drained the cells");
    assert!(
        c.charge_on(0, 1).is_err(),
        "no stock serves a charge past the limit"
    );
    assert_eq!(c.committed(), 1);
}

/// The pressure input's room moves only with what is committed: a fill, a flush past the cap and a drain are transfers.
#[test]
fn stock_transfers_do_not_move_the_input() {
    let c = Commit::new(Box::new(HostHarts::new(2)), 4);
    c.set_ram(1000);
    let room = |c: &Commit| c.input_room(|| 0).unwrap().0;
    c.charge_on(0, 2).unwrap(); // a fill: 2 used, 4 stocked
    assert_eq!(room(&c), 998);
    c.force(20);
    assert_eq!(room(&c), 978);
    for _ in 0..3 {
        c.credit_on(0, 3); // merges, then a flush past twice the batch
    }
    assert_eq!(c.committed(), 13);
    // (a merge is a credit the input sees only at the cell's next count: the flush counted it, the last merge is not yet counted)
    assert_eq!(room(&c), 1000 - 13 - 3);
    c.drain();
    assert_eq!(room(&c), 987);
}
