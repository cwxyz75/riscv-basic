//! H18: the reassembly and send buffers against a naive byte map, H14's RTO estimator against a floating-point reference,
//! and the sequence arithmetic at the wrap.
use nettcp::reasm::{max_ranges, Reasm};
use nettcp::rto::{Rto, GRANULARITY, MAX_RTO, MIN_RTO, MS};
use nettcp::sendbuf::SendBuf;
use nettcp::seq;
use std::collections::BTreeMap;

struct Rng(u64);
impl Rng {
    fn next(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.0 = x;
        x
    }
    fn below(&mut self, n: u64) -> u64 {
        self.next() % n.max(1)
    }
}

/// The reference: every byte ever accepted by absolute stream position, first copy wins.
struct Model {
    cap: usize,
    nxt: u64,
    read: u64,
    bytes: BTreeMap<u64, u8>,
}

impl Model {
    fn ready(&self) -> usize {
        (self.nxt - self.read) as usize
    }
    fn free(&self) -> usize {
        self.cap - self.ready()
    }
    /// The maximal runs of stored bytes beyond `nxt`, as absolute `[start, end)`, not counting a run that starts at `nxt` (it is
    /// about to be ready bytes).
    fn runs(bytes: &BTreeMap<u64, u8>, nxt: u64) -> Vec<(u64, u64)> {
        let mut v: Vec<(u64, u64)> = Vec::new();
        for (&p, _) in bytes.range(nxt..) {
            match v.last_mut() {
                Some(l) if l.1 == p => l.1 = p + 1,
                _ => v.push((p, p + 1)),
            }
        }
        if v.first().is_some_and(|&(a, _)| a == nxt) {
            v.remove(0);
        }
        v
    }
    fn ranges(bytes: &BTreeMap<u64, u8>, nxt: u64) -> usize {
        Model::runs(bytes, nxt).len()
    }
    /// Insert as the buffer should: cut to the window, keep first copies; a segment that needs a range past `max_ranges(cap)`
    /// displaces the farthest range if it starts nearer `nxt`, else it is dropped. Returns (advanced, dropped, pruned).
    fn insert(&mut self, off: usize, data: &[u8]) -> (usize, bool, bool) {
        let mut b = self.bytes.clone();
        if off < self.free() {
            for (i, &x) in data.iter().enumerate() {
                let rel = off + i;
                if rel >= self.free() {
                    break;
                }
                b.entry(self.nxt + rel as u64).or_insert(x);
            }
        }
        let mut pruned = false;
        if Model::ranges(&b, self.nxt) > max_ranges(self.cap) {
            // only a segment that touches no range can need one more
            let old = Model::runs(&self.bytes, self.nxt);
            let far = *old.last().expect("a bound of at least eight");
            if self.nxt + (off as u64) < far.0 {
                for p in far.0..far.1 {
                    b.remove(&p);
                }
                pruned = true;
            } else {
                return (0, true, false);
            }
        }
        self.bytes = b;
        let before = self.nxt;
        while self.bytes.contains_key(&self.nxt) {
            self.nxt += 1;
        }
        ((self.nxt - before) as usize, false, pruned)
    }
    fn read(&mut self, n: usize) -> Vec<u8> {
        let n = n.min(self.ready());
        let v: Vec<u8> = (0..n as u64)
            .map(|i| self.bytes[&(self.read + i)])
            .collect();
        for i in 0..n as u64 {
            self.bytes.remove(&(self.read + i));
        }
        self.read += n as u64;
        v
    }
}

fn model_run(
    seeds: std::ops::RangeInclusive<u64>,
    cap_of: impl Fn(&mut Rng) -> usize,
    steps: usize,
) -> (usize, usize) {
    let (mut dropped_seen, mut pruned_seen) = (0, 0);
    for seed in seeds {
        let mut r = Rng(seed * 7919 + 1);
        let cap = cap_of(&mut r);
        let mut real = Reasm::new(cap);
        let mut m = Model {
            cap,
            nxt: 0,
            read: 0,
            bytes: BTreeMap::new(),
        };
        for step in 0..steps {
            if r.below(4) == 0 {
                let n = r.below(80) as usize;
                let mut out = vec![0u8; n];
                let got = real.read(&mut out);
                let want = m.read(n);
                assert_eq!(
                    &out[..got],
                    &want[..],
                    "seed {seed} step {step}: bytes read"
                );
            } else {
                // overlaps, duplicates, holes and data past the window
                let off = r.below((cap + 40) as u64) as usize;
                let len = 1 + r.below(60) as usize;
                let data: Vec<u8> = (0..len).map(|_| r.next() as u8).collect();
                let got = real.insert(off, &data);
                let (adv, dropped, pruned) = m.insert(off, &data);
                assert_eq!(
                    (got.advanced, got.dropped_ooo, got.pruned_ooo),
                    (adv, dropped, pruned),
                    "seed {seed} step {step}: insert at {off} len {len}"
                );
                dropped_seen += usize::from(dropped);
                pruned_seen += usize::from(pruned);
            }
            assert_eq!(
                real.readable(),
                m.ready(),
                "seed {seed} step {step}: readable"
            );
            assert_eq!(real.free(), m.free(), "seed {seed} step {step}: free");
            assert!(real.ooo_ranges().len() <= max_ranges(cap));
            assert_eq!(
                real.ooo_ranges().len(),
                Model::ranges(&m.bytes, m.nxt),
                "seed {seed} step {step}: ranges"
            );
            let held: usize = real.ooo_ranges().iter().map(|&(a, b)| b - a).sum();
            assert!(
                real.readable() + held <= cap,
                "never beyond the reservation"
            );
            // the ranges are where the model's runs are, relative to RCV.NXT
            let want: Vec<(usize, usize)> = Model::runs(&m.bytes, m.nxt)
                .iter()
                .map(|&(a, b)| ((a - m.nxt) as usize, (b - m.nxt) as usize))
                .collect();
            assert_eq!(real.ooo_ranges(), want, "seed {seed} step {step}: where");
        }
    }
    (dropped_seen, pruned_seen)
}

#[test]
fn the_reassembly_buffer_matches_a_byte_map_over_random_segments() {
    let (dropped, pruned) = model_run(1..=300, |r| 64 + r.below(300) as usize, 400);
    assert!(dropped > 0, "the bound was exercised");
    assert!(pruned > 0, "the far-end pruning was exercised");
}

#[test]
fn the_bound_scales_with_the_buffer_in_the_model() {
    // 9,000 to 20,000 bytes: a bound of 8 to 19 ranges
    let (dropped, pruned) = model_run(1..=40, |r| 9000 + r.below(11000) as usize, 600);
    assert!(dropped + pruned > 0);
}

#[test]
fn first_copy_wins() {
    let mut r = Reasm::new(100);
    r.insert(10, b"AAAAA");
    r.insert(12, b"BBBBBBBBBB"); // overlaps: only the new tail may land
    r.insert(0, b"0123456789");
    let mut out = [0u8; 32];
    let n = r.read(&mut out);
    assert_eq!(&out[..n], b"0123456789AAAAABBBBBBB");
    // a re-sent copy with other contents changes nothing
    let adv = r.insert(0, b"zzz");
    assert_eq!(
        adv.advanced, 3,
        "new in-order bytes are new: nothing was there at offset 0 after the read"
    );
}

#[test]
fn nothing_is_stored_beyond_the_window() {
    let mut r = Reasm::new(16);
    assert_eq!(r.insert(0, &[1u8; 40]).advanced, 16);
    assert_eq!(r.free(), 0);
    assert_eq!(r.insert(0, &[2u8; 4]).advanced, 0);
    assert_eq!(r.insert(3, &[2u8; 4]).advanced, 0);
    let mut out = [0u8; 4];
    assert_eq!(r.read(&mut out), 4);
    assert_eq!(r.free(), 4);
    assert_eq!(
        r.insert(0, &[9u8; 20]).advanced,
        4,
        "space freed by the reader is usable, up to it only"
    );
}

#[test]
fn the_bound_is_derived_from_the_buffer() {
    assert_eq!(max_ranges(0), 8);
    assert_eq!(max_ranges(1000), 8);
    assert_eq!(max_ranges(8 * 1024), 8);
    assert_eq!(max_ranges(128 * 1024), 128);
    assert_eq!(max_ranges(6 << 20), 6144);
}

#[test]
fn a_range_past_the_bound_is_dropped() {
    for (cap, bound) in [(1000usize, 8usize), (128 * 1024, 128)] {
        let mut r = Reasm::new(cap);
        assert_eq!(max_ranges(cap), bound);
        for i in 0..bound {
            let x = r.insert(10 + i * 10, b"xx");
            assert!(!x.dropped_ooo && !x.pruned_ooo, "range {i}");
        }
        // farther than every other: dropped
        let x = r.insert(10 + bound * 10, b"xx");
        assert!(x.dropped_ooo && !x.pruned_ooo);
        // a segment that merges into an existing range is not a new one
        assert!(!r.insert(11, b"xxx").dropped_ooo);
        assert_eq!(r.ooo_ranges().len(), bound);
        // filling the first hole releases everything contiguous with it
        let x = r.insert(0, &[7u8; 10]);
        assert!(x.filled_hole);
        assert_eq!(x.advanced, 10 + 4);
    }
}

#[test]
fn a_nearer_segment_displaces_the_farthest_range() {
    let mut r = Reasm::new(1000);
    for i in 0..8 {
        r.insert(10 + i * 10, &[i as u8 + 1; 2]);
    }
    // nearer than all of them: the farthest (at 80) goes, this one stays
    let x = r.insert(5, b"N");
    assert!(x.pruned_ooo && !x.dropped_ooo);
    let ranges = r.ooo_ranges();
    assert_eq!(ranges.len(), 8);
    assert_eq!(ranges[0], (5, 6));
    assert_eq!(
        *ranges.last().unwrap(),
        (70, 72),
        "the one at 80 was pruned"
    );
    // between: nearer than the farthest (70) but farther than most
    let x = r.insert(65, b"M");
    assert!(x.pruned_ooo);
    assert_eq!(*r.ooo_ranges().last().unwrap(), (65, 66));
    // farther than the farthest left: dropped
    let x = r.insert(900, b"F");
    assert!(x.dropped_ooo && !x.pruned_ooo);
    // the bytes of a pruned range never come back: fill everything up to 72
    let x = r.insert(0, &[0u8; 72]);
    assert_eq!(x.advanced, 72);
    let mut out = vec![0u8; 100];
    let n = r.read(&mut out);
    assert!(
        out[..n].iter().all(|&b| b != 8),
        "no byte of the pruned range (8s) is delivered"
    );
}

#[test]
fn ranges_survive_growth() {
    let mut r = Reasm::new(1000);
    // rotate the ring: take some bytes first
    r.insert(0, &[9u8; 700]);
    let mut gone = vec![0u8; 650];
    assert_eq!(r.read(&mut gone), 650);
    r.insert(100, b"AAAA");
    r.insert(120, b"BBBB");
    r.insert(300, b"CC");
    let before: Vec<(usize, usize)> = r.ooo_ranges().to_vec();
    let free_before = r.free();
    r.grow(5000);
    assert_eq!(r.capacity(), 5000);
    assert_eq!(
        r.ooo_ranges(),
        &before[..],
        "offsets from RCV.NXT are unchanged"
    );
    assert_eq!(r.free(), free_before + 4000);
    // never shrinks
    r.grow(10);
    assert_eq!(r.capacity(), 5000);
    // fill the holes and read the whole stream back
    let mut want: Vec<u8> = vec![9u8; 50];
    let gap = |from: usize, to: usize, b: u8| vec![b; to - from];
    r.insert(124, &gap(124, 300, 4));
    r.insert(104, &gap(104, 120, 3));
    r.insert(0, &gap(0, 100, 2));
    want.extend(gap(0, 100, 2));
    want.extend_from_slice(b"AAAA");
    want.extend(gap(104, 120, 3));
    want.extend_from_slice(b"BBBB");
    want.extend(gap(124, 300, 4));
    want.extend_from_slice(b"CC");
    let mut out = vec![0u8; 2000];
    let n = r.read(&mut out);
    assert_eq!(&out[..n], &want[..]);
    assert_eq!(
        r.insert(0, b"z").advanced,
        1,
        "and it takes more bytes after"
    );
}

#[test]
fn the_slack_is_room_beyond_the_size() {
    let mut r = Reasm::with_slack(100, 7);
    assert_eq!((r.capacity(), r.physical(), r.free()), (100, 107, 100));
    // bytes past the nominal size land in the slack and are held
    let x = r.insert(0, &[3u8; 110]);
    assert_eq!(x.advanced, 107);
    assert_eq!((r.readable(), r.free()), (107, 0));
    let mut out = [0u8; 50];
    assert_eq!(r.read(&mut out), 50);
    assert_eq!(r.free(), 43, "free is measured against the nominal size");
    r.grow(200);
    assert_eq!((r.capacity(), r.physical()), (200, 207), "the slack stays");
}

#[test]
fn an_insert_reads_only_the_ranges_it_touches() {
    const CAP: usize = 8 << 20; // bound 8192: room for 6,000 ranges and 1,000 more
                                // returns (visits of 1,000 inserts into gaps, of 1,000 that bridge, of one past the bound, of one that displaces)
    let run = |n: usize| -> (u64, u64) {
        // layout A: n ranges of 4 bytes, 1,000 apart; one isolated byte into each gap, round and round
        let mut r = Reasm::new(CAP);
        for i in 0..n {
            assert!(!r.insert(100 + 1000 * i, &[1u8; 4]).dropped_ooo);
        }
        assert_eq!(r.ooo_ranges().len(), n);
        let v0 = r.ranges_visited();
        for k in 0..1000usize {
            let (i, round) = (k % n, k / n);
            let x = r.insert(100 + 1000 * i + 500 + 2 * round, &[2u8]);
            assert!(!x.dropped_ooo && !x.pruned_ooo);
        }
        let gaps = r.ranges_visited() - v0;
        assert_eq!(r.ooo_ranges().len(), n + 1000);
        // layout B: ranges of 4 bytes with a one-byte gap; one-byte segments that bridge two neighbours
        let mut bridged = 0usize;
        let mut visits = 0u64;
        while bridged < 1000 {
            let mut r = Reasm::new(CAP);
            for i in 0..n {
                r.insert(100 + 5 * i, &[1u8; 4]);
            }
            assert_eq!(r.ooo_ranges().len(), n);
            let take = (n - 1).min(1000 - bridged);
            let v0 = r.ranges_visited();
            for i in 0..take {
                r.insert(104 + 5 * i, &[2u8]);
            }
            visits += r.ranges_visited() - v0;
            assert_eq!(r.ooo_ranges().len(), n - take);
            bridged += take;
        }
        (gaps, visits)
    };
    let small = run(60);
    let large = run(6000);
    assert_eq!(small, large, "the same reads at 60 and at 6,000 ranges");
    assert!(small.0 <= 3 * 1000 && small.1 <= 3 * 1000, "{small:?}");
    // a segment past the bound reads the farthest range once, however many there are
    for (cap, n) in [(128 * 1024usize, 128usize), (CAP, 8192)] {
        let mut r = Reasm::new(cap);
        for i in 0..n {
            r.insert(10 + 8 * i, &[1u8; 2]);
        }
        assert_eq!(r.ooo_ranges().len(), n);
        let v0 = r.ranges_visited();
        let x = r.insert(10 + 8 * n + 100, &[5u8]);
        assert!(x.dropped_ooo);
        let far = r.ranges_visited() - v0;
        let v0 = r.ranges_visited();
        let x = r.insert(1, &[5u8]);
        assert!(x.pruned_ooo);
        let near = r.ranges_visited() - v0;
        assert!(
            far <= 2 && near <= 3,
            "far {far}, near {near} at {n} ranges"
        );
    }
}

#[test]
fn the_send_buffer_is_a_ring() {
    let mut s = SendBuf::new(10);
    assert_eq!(s.push(b"abcdefgh"), 8);
    assert_eq!(s.push(b"ijklm"), 2);
    let mut o = [0u8; 4];
    assert_eq!(s.peek(3, &mut o), 4);
    assert_eq!(&o, b"defg");
    s.ack(6);
    assert_eq!((s.len(), s.free()), (4, 6));
    assert_eq!(s.push(b"123456789"), 6);
    let mut o = [0u8; 20];
    let n = s.peek(0, &mut o);
    assert_eq!(&o[..n], b"ghij123456");
    assert_eq!(s.peek(10, &mut o), 0);
    s.ack(99);
    assert!(s.is_empty());
}

#[test]
fn the_send_buffer_grows_without_losing_or_moving_a_byte() {
    let mut s = SendBuf::new(10);
    s.push(b"abcdefgh");
    s.ack(6); // head is at 6
    assert_eq!(s.push(b"ijklmnop"), 8); // wraps; "ghijklmnop" held
    s.grow(25);
    assert_eq!((s.capacity(), s.len(), s.free()), (25, 10, 15));
    let mut o = [0u8; 30];
    let n = s.peek(0, &mut o);
    assert_eq!(&o[..n], b"ghijklmnop");
    assert_eq!(s.push(b"0123456789abcdefghij"), 15);
    s.ack(3);
    let n = s.peek(0, &mut o);
    assert_eq!(&o[..n], b"jklmnop0123456789abcde");
    s.grow(5);
    assert_eq!(s.capacity(), 25, "never shrinks");
}

#[test]
fn sequence_numbers_compare_across_the_wrap() {
    let a = u32::MAX - 5;
    let b = 10u32;
    assert!(seq::lt(a, b) && seq::gt(b, a) && seq::le(a, a) && seq::ge(b, b));
    assert!(seq::in_range(2, a, 20) && !seq::in_range(30, a, 20) && !seq::in_range(a - 1, a, 20));
    assert_eq!(seq::dist(a, b), 16);
    assert!(!seq::lt(5, 5));
    // half the space away is "before" in one direction only
    assert!(seq::lt(0, 0x7fff_ffff) && seq::gt(0, 0x8000_0001));
}

// ---- H14: the RTO estimator against a floating-point reference ----

fn reference(samples: &[f64]) -> f64 {
    let (mut srtt, mut rttvar) = (0.0f64, 0.0f64);
    let mut rto = 1.0;
    for (i, &r) in samples.iter().enumerate() {
        if i == 0 {
            srtt = r;
            rttvar = r / 2.0;
        } else {
            rttvar = 0.75 * rttvar + 0.25 * (srtt - r).abs();
            srtt = 0.875 * srtt + 0.125 * r;
        }
        rto = (srtt + (4.0 * rttvar).max(0.001)).clamp(0.2, 60.0);
    }
    rto
}

#[test]
fn the_estimator_matches_a_floating_point_reference_within_a_granule() {
    for seed in 1..=500u64 {
        let mut r = Rng(seed);
        let n = 1 + r.below(40) as usize;
        let ms: Vec<u64> = (0..n).map(|_| 1 + r.below(900)).collect();
        let mut e = Rto::new();
        for &x in &ms {
            e.sample(x * MS);
        }
        let want = reference(&ms.iter().map(|&x| x as f64 / 1000.0).collect::<Vec<_>>());
        let got = e.rto() as f64 / 1e9;
        // integer division loses under a nanosecond per step, so within a granule is generous but meaningful
        assert!(
            (got - want).abs() <= GRANULARITY as f64 / 1e9,
            "seed {seed}: {got} against {want}"
        );
    }
}

#[test]
fn rfc_6298_worked_examples() {
    let mut e = Rto::new();
    assert_eq!(e.rto(), 1000 * MS, "initial RTO 1 s");
    e.sample(100 * MS);
    // first sample: SRTT = R, RTTVAR = R/2, RTO = SRTT + 4 RTTVAR = 100 + 200 = 300 ms
    assert_eq!(
        (e.srtt(), e.rttvar(), e.rto()),
        (Some(100 * MS), 50 * MS, 300 * MS)
    );
    e.sample(180 * MS);
    // RTTVAR = 0.75*50 + 0.25*80 = 57.5; SRTT = 0.875*100 + 0.125*180 = 110; RTO = 110 + 230 = 340
    assert_eq!(
        (e.srtt(), e.rttvar(), e.rto()),
        (Some(110 * MS), 57_500_000, 340 * MS)
    );
    // a tiny round trip: the 200 ms floor
    let mut f = Rto::new();
    for _ in 0..30 {
        f.sample(MS / 10);
    }
    assert_eq!(f.rto(), MIN_RTO);
    // backoff doubles and stops at 60 s
    let g = Rto::new();
    assert_eq!(
        [g.backed_off(0), g.backed_off(1), g.backed_off(3)],
        [1000 * MS, 2000 * MS, 8000 * MS]
    );
    assert_eq!(g.backed_off(20), MAX_RTO);
    // a retransmitted SYN makes the first data timeout 3 s (5.7)
    let mut h = Rto::new();
    h.after_syn_retransmit();
    assert_eq!(h.rto(), 3000 * MS);
}

#[test]
fn a_heap_with_no_room_is_a_refusal_not_a_panic() {
    use nettcp::sendbuf::SendBuf;
    // (a request no allocator can meet)
    let huge = usize::MAX / 4;
    assert!(nettcp::footprint::try_zeroed(huge).is_none());
    assert!(SendBuf::try_new(huge).is_none());
    assert!(Reasm::try_with_slack(huge, 0).is_none());
    // growth is all or nothing: a refusal leaves the ring and what it holds as they were
    let mut s = SendBuf::new(8);
    assert_eq!(s.push(b"abcdef"), 6);
    assert!(!s.grow(huge));
    assert_eq!(s.capacity(), 8);
    let mut out = [0u8; 6];
    assert_eq!(s.peek(0, &mut out), 6);
    assert_eq!(&out, b"abcdef");
    assert!(s.grow(32));
    assert_eq!(s.capacity(), 32);
    let mut r = Reasm::new(16);
    assert!(!r.grow(huge));
    assert_eq!(r.capacity(), 16);
    assert!(r.grow(64));
    assert_eq!(r.capacity(), 64);
}

#[test]
fn the_footprint_is_what_the_heap_commits() {
    use nettcp::footprint::heap_footprint as fp;
    assert_eq!(fp(0), 0);
    assert!(
        fp(1) >= 4096 && fp(1) < 4200,
        "a page and its share of the chunk's page 0"
    );
    assert!(fp(4096) < 4200);
    // a 128 KiB ring takes a chunk of its own (63 usable pages hold one run of 32), and one a byte bigger is its own mapping, charged no less
    assert_eq!(fp(128 * 1024), 64 * 4096);
    assert_eq!(
        fp(128 * 1024 + 1),
        64 * 4096,
        "the charge does not fall past the edge"
    );
    assert_eq!(fp(65 * 4096), 65 * 4096);
    // never less than the bytes asked for
    for n in (1..300_000).step_by(997) {
        assert!(fp(n) >= n, "{n}");
    }
}

#[test]
fn what_a_conn_will_charge_is_known_before_it_is_built_and_is_what_it_charges() {
    use nettcp::conn::{Config, Conn, Tuple};
    let cfg = Config {
        snd_buf: 16 * 1024,
        rcv_buf: 128 * 1024,
        snd_buf_max: 1 << 20,
        rcv_buf_max: 6 << 20,
        ..Config::default()
    };
    let a = Conn::connect(
        Tuple {
            local: [10, 0, 0, 1],
            lport: 1,
            remote: [10, 0, 0, 2],
            rport: 2,
        },
        100,
        cfg,
        0,
    );
    assert_eq!(a.charged_bytes(), Conn::charge_bound(&cfg));
}

#[test]
fn the_footprint_never_falls_as_a_ring_grows() {
    use nettcp::footprint::heap_footprint as fp;
    let mut last = 0;
    for n in 1..=(2 << 20) {
        let f = fp(n);
        assert!(f >= last, "{n}: {f} after {last}");
        last = f;
    }
}

thread_local! {
    static NO_ROOM: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

fn heap(_size: usize, _count: usize) -> bool {
    !NO_ROOM.with(|r| r.get())
}

/// NLIM3: a new out-of-order range is a row a map may have to allocate a node for; with no room in the heap the segment is dropped
/// (counted, as a range past the bound is), nothing changes, and nothing aborts. In-order data is not a row.
#[test]
fn a_heap_with_no_room_drops_a_segment_that_needs_a_new_range() {
    let mut r = Reasm::new(1 << 20);
    r.set_room(Some(heap));
    assert!(
        !r.insert(100, &[1u8; 4]).dropped_ooo,
        "with room it is kept"
    );
    NO_ROOM.with(|n| n.set(true));
    let x = r.insert(500, &[2u8; 4]);
    assert!(x.dropped_ooo, "a new range with no room is dropped");
    assert_eq!(r.ooo_ranges().len(), 1, "and nothing changed");
    // (a segment that merges ranges puts the merged row back, which may need a node too: it is asked as well)
    assert!(r.insert(104, &[3u8; 4]).dropped_ooo);
    assert_eq!(r.ooo_ranges().len(), 1);
    assert!(
        !r.insert(0, &[4u8; 100]).dropped_ooo,
        "in-order data is not a row"
    );
    NO_ROOM.with(|n| n.set(false));
    assert!(
        !r.insert(600, &[5u8; 4]).dropped_ooo,
        "with room again it is kept"
    );
}
