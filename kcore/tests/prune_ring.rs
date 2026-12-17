//! `AddressSpace::pruned_in` against a log of every table free (T372): never `Some(false)` when a logged free since `since` overlaps the range asked
//! about, `None` exactly when more than `PRUNE_RING` frees came, and `Some(true)` only for a free whose widened range (the span of the largest table that
//! went) reaches the range.
mod common;
use common::{FakeMem, Rng};
use kcore::aspace::{AddressSpace, Vmos, PRUNE_RING};
use kcore::frame::FrameDb;
use kcore::job::{JobId, Jobs, Limits};
use kcore::pagetable::{PageTable, Perms, Sv39};
use kcore::Mm;

const BASE: u64 = 0x10_0000_0000;
const SPAN_2M: u64 = 1 << 21;
const SPAN_1G: u64 = 1 << 30;

#[test]
fn the_ring_never_misses_a_free_that_overlaps() {
    let mut rng = Rng::new(372);
    let mut mm = Mm {
        db: FrameDb::new(300, 6000),
        mem: FakeMem::default(),
    };
    let mut vmos = Vmos::new();
    let mut jobs = Jobs::new();
    let job = jobs.create(JobId::ROOT, Limits::UNLIMITED).unwrap();
    let mut a = AddressSpace::new(PageTable::<Sv39>::create(&mut mm).unwrap());
    // every free that freed a table: (gen after it, the pages asked)
    let mut log: Vec<(u32, u64, u64)> = Vec::new();
    let (mut frees, mut queries, mut somes, mut nones) = (0u32, 0u32, 0u32, 0u32);
    while frees < 10_000 {
        // a region somewhere in four gigabytes, mapped and unmapped, its tables freed
        let start =
            BASE + rng.below(4) * SPAN_1G + rng.below(512) * SPAN_2M + rng.below(512) * 4096;
        let big = rng.chance(10);
        let n = 1 + rng.below(if big { 3000 } else { 40 });
        a.reserve_tables(&mut mm, &mut jobs, job, start, n).unwrap();
        let vmo = vmos.create(&mut jobs, n).id;
        let vr_1738 = vmos.vr(vmo);
        a.map_region(&mut vmos, start, n, vr_1738, 0, Perms::RW)
            .unwrap();
        vmos.release(&mut mm, &mut jobs, vmo).unwrap();
        a.unmap_region(&mut mm, &mut vmos, &mut jobs, start)
            .unwrap();
        let before = a.prune_gen();
        let freed = a.release_tables(&mut mm, &mut jobs, job, start, n);
        assert_eq!(
            freed > 0,
            a.prune_gen() != before,
            "a free counts when a table went"
        );
        if freed > 0 {
            frees += 1;
            log.push((a.prune_gen(), start, n * 4096));
        }
        // a few queries about a window back in time and a range near the free
        for _ in 0..3 {
            let now = a.prune_gen();
            let back = (rng.below(PRUNE_RING as u64 + 4) as u32).min(now);
            let since = now.wrapping_sub(back);
            let q_lo = BASE + rng.below(4) * SPAN_1G + rng.below(512) * SPAN_2M;
            let q_hi = q_lo + 1 + rng.below(1 << 24);
            let got = a.pruned_in(since, q_lo, q_hi);
            queries += 1;
            if back as usize > PRUNE_RING {
                assert_eq!(got, None, "more frees than the ring holds");
                nones += 1;
                continue;
            }
            let truth = log.iter().any(|&(g, s, len)| {
                g.wrapping_sub(since) <= back && g != since && s < q_hi && q_lo < s + len
            });
            if truth {
                assert_eq!(
                    got,
                    Some(true),
                    "a free since {since} overlaps [{q_lo:#x},{q_hi:#x}) and the ring missed it"
                );
            }
            if got == Some(true) {
                somes += 1;
                // only a free whose widened span reaches the range may say so
                let widened = log.iter().any(|&(g, s, len)| {
                    g.wrapping_sub(since) <= back
                        && g != since
                        && (s & !(SPAN_1G - 1)) < q_hi
                        && q_lo < (s + len + SPAN_1G - 1) & !(SPAN_1G - 1)
                });
                assert!(widened, "Some(true) with no free near the range");
            }
        }
    }
    assert!(
        queries > 20_000 && somes > 0 && nones > 0,
        "the run exercised both answers ({somes}, {nones})"
    );
}

#[test]
fn a_free_outside_the_range_does_not_count() {
    let mut mm = Mm {
        db: FrameDb::new(300, 600),
        mem: FakeMem::default(),
    };
    let mut vmos = Vmos::new();
    let mut jobs = Jobs::new();
    let job = jobs.create(JobId::ROOT, Limits::UNLIMITED).unwrap();
    let mut a = AddressSpace::new(PageTable::<Sv39>::create(&mut mm).unwrap());
    let far = BASE + 3 * SPAN_1G;
    let near = BASE;
    for at in [far, near] {
        a.reserve_tables(&mut mm, &mut jobs, job, at, 4).unwrap();
    }
    let since = a.prune_gen();
    let vmo = vmos.create(&mut jobs, 4).id;
    let vr_4663 = vmos.vr(vmo);
    a.map_region(&mut vmos, far, 4, vr_4663, 0, Perms::RW)
        .unwrap();
    vmos.release(&mut mm, &mut jobs, vmo).unwrap();
    a.unmap_region(&mut mm, &mut vmos, &mut jobs, far).unwrap();
    assert!(a.release_tables(&mut mm, &mut jobs, job, far, 4) > 0);
    assert_eq!(a.prune_gen(), since + 1);
    assert_eq!(
        a.pruned_in(since, near, near + 4 * 4096),
        Some(false),
        "a table freed elsewhere"
    );
    assert_eq!(
        a.pruned_in(since, far, far + 4096),
        Some(true),
        "a table freed inside"
    );
    assert_eq!(
        a.pruned_in(since + 1, far, far + 4096),
        Some(false),
        "nothing since"
    );
}

/// A table freed because of one range also takes with it the tables of what the range's neighbours built in it: the record is widened to the table's span.
#[test]
fn a_free_covers_the_whole_span_of_the_table_that_went() {
    let mut mm = Mm {
        db: FrameDb::new(300, 600),
        mem: FakeMem::default(),
    };
    let mut jobs = Jobs::new();
    let job = jobs.create(JobId::ROOT, Limits::UNLIMITED).unwrap();
    let mut a = AddressSpace::new(PageTable::<Sv39>::create(&mut mm).unwrap());
    let (x, y) = (BASE, BASE + 100 * 4096); // one level-0 table, two plans
    a.reserve_tables(&mut mm, &mut jobs, job, x, 4).unwrap();
    a.reserve_tables(&mut mm, &mut jobs, job, y, 4).unwrap();
    a.reserve_tables(&mut mm, &mut jobs, job, BASE + SPAN_2M, 4)
        .unwrap(); // (keeps the level above)
    let since = a.prune_gen();
    assert!(
        a.release_tables(&mut mm, &mut jobs, job, x, 4) > 0,
        "the shared table went"
    );
    assert_eq!(
        a.pruned_in(since, y, y + 4 * 4096),
        Some(true),
        "y's table is the one that went"
    );
    assert_eq!(
        a.pruned_in(since, BASE + SPAN_2M, BASE + SPAN_2M + 4096),
        Some(false),
        "the next table did not"
    );
}

/// A level-1 table that goes covers its whole gigabyte, whatever pages were asked (T372 review).
#[test]
fn a_higher_table_that_goes_widens_the_record_to_its_span() {
    let mut mm = Mm {
        db: FrameDb::new(300, 600),
        mem: FakeMem::default(),
    };
    let mut jobs = Jobs::new();
    let job = jobs.create(JobId::ROOT, Limits::UNLIMITED).unwrap();
    let mut a = AddressSpace::new(PageTable::<Sv39>::create(&mut mm).unwrap());
    a.reserve_tables(&mut mm, &mut jobs, job, BASE, 4).unwrap();
    let since = a.prune_gen();
    assert_eq!(
        a.release_tables(&mut mm, &mut jobs, job, BASE, 4),
        2,
        "both tables went"
    );
    let last = BASE + SPAN_1G - 4096;
    assert_eq!(
        a.pruned_in(since, last, last + 4096),
        Some(true),
        "the gigabyte's last page"
    );
    assert_eq!(
        a.pruned_in(since, BASE + SPAN_1G, BASE + SPAN_1G + 4096),
        Some(false)
    );
}
