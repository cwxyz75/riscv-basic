//! OQ1 (OD464, the one-queue plan 2.3 and its acceptance check): the rights records of a socket end (`kcore::sockbuf::RightsQ`) against a reference list of `(position, span, id)`.
//! A random walk of writes (with a record and without), reads of random sizes (committed, aborted, peeked) over a stream whose bytes are only counted, asserting after every step:
//!
//! * **every record is delivered once, with the read that takes its first byte**: the id a commit hands back is the reference's record whose position the committed bytes cover, and
//!   a commit that covers none hands back nothing; a record whose byte is not yet taken is still queued, in order, with its position and span;
//! * **no read crosses a span's end after taking a record, and none takes two**: the bytes `bound` allows end at `position + span` of the record they take;
//! * a peek or an abort changes nothing (no record leaves);
//! * the ring **refuses the 65th record** (the write queues nothing and the entry comes back) and `wait` is set then, **cleared when a record leaves**, never before;
//! * at the end every record written has been delivered exactly once.
//!
//! The reference does not use `bound`'s formula: it finds the records whose first byte lies in the bytes a read commits and checks the properties of the read as the Linux rule states them.
//! Mutation: with `--features fault-rightsq-bound-max` (`bound` returns the whole size) it must fail: a read goes on past a span and takes two records.
use abi::limits::SOCKET_RIGHTS_MAX;
use kcore::sockbuf::RightsQ;
use std::collections::VecDeque;

mod common;
use common::{Rng, SEEDS, STEPS};

/// One record of the reference: the position of the first byte, the bytes written with it, and the id of what it carries.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Rec {
    pos: u64,
    span: u32,
    id: u64,
}

struct World {
    q: RightsQ<u64>,
    refs: VecDeque<Rec>,
    /// The stream's counts: bytes ever written, bytes ever taken.
    written: u64,
    taken: u64,
    next_id: u64,
    delivered: Vec<u64>,
    pushed: Vec<u64>,
    /// Whether a push was refused and no record has left since.
    refused: bool,
    seed: u64,
}

impl World {
    fn new(seed: u64) -> World {
        World {
            q: RightsQ::new().unwrap(),
            refs: VecDeque::new(),
            written: 0,
            taken: 0,
            next_id: 1,
            delivered: Vec::new(),
            pushed: Vec::new(),
            refused: false,
            seed,
        }
    }

    fn write(&mut self, n: u32, rights: bool) {
        if !rights {
            self.written += u64::from(n);
            return;
        }
        let id = self.next_id;
        let r = self.q.push(self.written, n, id);
        if self.refs.len() == SOCKET_RIGHTS_MAX {
            // (a full ring: the entry comes back, nothing queues, the writer must not have written its bytes)
            assert_eq!(r, Err(id), "seed {}: the 65th record is refused", self.seed);
            assert!(self.q.wait(), "seed {}: a refusal sets wait", self.seed);
            self.refused = true;
        } else {
            assert_eq!(r, Ok(()), "seed {}: room in the ring", self.seed);
            self.refs.push_back(Rec {
                pos: self.written,
                span: n,
                id,
            });
            self.pushed.push(id);
            self.next_id += 1;
            self.written += u64::from(n);
        }
    }

    /// The reference's answer to "which records' first byte lies in `[from, from + n)`".
    fn covered(&self, from: u64, n: u64) -> Vec<Rec> {
        self.refs
            .iter()
            .filter(|r| r.pos >= from && r.pos < from + n)
            .copied()
            .collect()
    }

    /// A read (or peek) of at most `want` bytes of what is queued; `how`: 0 commit, 1 abort, 2 peek.
    fn read(&mut self, want: usize, how: u8) {
        let queued = (self.written - self.taken) as usize;
        let max = want.min(queued);
        if max == 0 {
            return;
        }
        let (n, hit) = self.q.bound(self.taken, max);
        let seed = self.seed;
        assert!(n >= 1 && n <= max, "seed {seed}: bound {n} of {max} bytes");
        let cov = self.covered(self.taken, n as u64);
        // no read takes two records
        assert!(
            cov.len() <= 1,
            "seed {seed}: a read of {n} bytes from {} takes {} records",
            self.taken,
            cov.len()
        );
        // `hit` is exactly "the read takes a record's first byte"
        assert_eq!(hit, cov.len() == 1, "seed {seed}: hit");
        // no read crosses a span's end after taking a record
        if let Some(r) = cov.first() {
            assert!(
                self.taken + n as u64 <= r.pos + u64::from(r.span),
                "seed {seed}: a read ending at {} crosses the span end {} of record {}",
                self.taken + n as u64,
                r.pos + u64::from(r.span),
                r.id
            );
            // (and it ends *at* the span's end, unless the caller asked for less)
            let to_end = (r.pos + u64::from(r.span) - self.taken) as usize;
            assert_eq!(
                n,
                to_end.min(max),
                "seed {seed}: the read ends at the span's end or at what was asked"
            );
        } else {
            assert_eq!(
                n, max,
                "seed {seed}: with no record in reach the read takes what it asked"
            );
        }
        if how != 0 {
            // a peek and an abort leave every record queued
            return;
        }
        let new_front = self.taken + n as u64;
        let got = self.q.take_front_if_before(new_front);
        match cov.first() {
            Some(r) => {
                assert_eq!(
                    got,
                    Some(r.id),
                    "seed {seed}: the record whose byte the read took is delivered with it"
                );
                self.delivered.push(r.id);
                assert_eq!(self.refs.pop_front(), Some(*r));
                self.refused = false;
            }
            None => assert_eq!(
                got, None,
                "seed {seed}: a read that takes no record's byte delivers none"
            ),
        }
        self.taken = new_front;
    }

    fn check(&self) {
        let seed = self.seed;
        assert_eq!(self.q.len(), self.refs.len(), "seed {seed}: records queued");
        assert_eq!(
            self.q.is_full(),
            self.refs.len() == SOCKET_RIGHTS_MAX,
            "seed {seed}: is_full"
        );
        assert_eq!(self.q.is_empty(), self.refs.is_empty());
        let seen: Vec<(u64, u32, u64)> = self.q.iter().map(|r| (r.pos, r.span, r.e)).collect();
        let want: Vec<(u64, u32, u64)> = self.refs.iter().map(|r| (r.pos, r.span, r.id)).collect();
        assert_eq!(
            seen, want,
            "seed {seed}: the ring is the reference list, in order"
        );
        assert_eq!(
            self.q.wait(),
            self.refused,
            "seed {seed}: wait is set by a refusal and cleared when a record leaves"
        );
        // a record is never behind the front
        for r in &self.refs {
            assert!(
                r.pos >= self.taken,
                "seed {seed}: record {} is behind the front",
                r.id
            );
        }
    }

    /// Drain: read everything, then every record has been delivered exactly once.
    fn finish(&mut self) {
        while self.written > self.taken {
            self.read(1 + 64 * 1024, 0);
            self.check();
        }
        assert!(self.refs.is_empty() && self.q.is_empty());
        assert!(
            self.delivered.windows(2).all(|p| p[0] < p[1]),
            "seed {}: records are delivered once each, in stream order",
            self.seed
        );
        let mut d = self.delivered.clone();
        d.dedup();
        assert_eq!(
            d.len(),
            self.delivered.len(),
            "seed {}: no record twice",
            self.seed
        );
        assert_eq!(
            self.delivered, self.pushed,
            "seed {}: every record once, in order",
            self.seed
        );
    }
}

#[test]
fn records_ride_the_stream_against_a_reference() {
    for seed in 1..=SEEDS {
        let mut rng = Rng::new(seed);
        let mut w = World::new(seed);
        // (the walk's mode changes: some seeds write mostly records to fill the ring, some read rarely)
        let write_pct = 30 + rng.below(50);
        for _ in 0..STEPS {
            if rng.chance(write_pct) {
                let n = match rng.below(4) {
                    0 => 1,
                    1 => 1 + rng.below(8) as u32,
                    2 => 1 + rng.below(100) as u32,
                    _ => 1 + rng.below(5000) as u32,
                };
                w.write(n, rng.chance(60));
            } else {
                let want = match rng.below(4) {
                    0 => 1,
                    1 => 1 + rng.below(8) as usize,
                    2 => 1 + rng.below(100) as usize,
                    _ => 1 + rng.below(8000) as usize,
                };
                // a commit, an abort, a peek
                let how = match rng.below(10) {
                    0..=5 => 0,
                    6..=7 => 1,
                    _ => 2,
                };
                w.read(want, how);
            }
            w.check();
        }
        w.finish();
    }
}

/// The ring refuses at 64 and says so, whatever the bytes; `wait` clears when one leaves; a record never moves after a refusal.
#[test]
fn the_ring_refuses_at_its_size_and_wait_clears_when_a_record_leaves() {
    let mut w = World::new(0);
    for _ in 0..SOCKET_RIGHTS_MAX {
        w.write(3, true);
        w.check();
    }
    assert!(w.q.is_full());
    assert!(!w.q.wait(), "a full ring is not a refusal");
    w.write(1, true);
    w.check();
    w.write(1, true);
    w.check();
    assert!(w.q.wait());
    // a plain write, a peek and an aborted read leave it set
    w.write(5, false);
    w.read(1, 2);
    w.read(1, 1);
    w.check();
    assert!(w.q.is_full() && w.q.wait());
    // the read that takes the first record's byte takes it out: the ring has room again and the refusal is forgotten
    w.read(1, 0);
    w.check();
    assert!(!w.q.is_full() && !w.q.wait());
    w.write(1, true);
    w.check();
    assert!(
        w.q.is_full() && !w.q.wait(),
        "full again by a record that fitted is no refusal"
    );
}

/// One record per read, whatever the sizes: 100 one-byte writes with records read in one 4,096-byte read each, 64 at a time.
#[test]
fn a_big_read_takes_one_record_at_a_time() {
    let mut w = World::new(0);
    for _ in 0..SOCKET_RIGHTS_MAX {
        w.write(1, true);
    }
    for i in 0..SOCKET_RIGHTS_MAX {
        let before = w.delivered.len();
        w.read(4096, 0);
        assert_eq!(
            w.delivered.len(),
            before + 1,
            "read {i} takes exactly one record"
        );
        w.check();
    }
    w.finish();
}

/// A record's span is the bytes of one write: a read that starts before it takes the earlier bytes and the record, and stops at the span's end.
#[test]
fn a_read_that_begins_earlier_ends_at_the_records_span() {
    let mut q = RightsQ::<u64>::new().unwrap();
    // "12" plain, "3" with a record, "45" plain: positions 0..2, 2..3, 3..5
    q.push(2, 1, 7).unwrap();
    assert_eq!(
        q.bound(0, 64),
        (3, true),
        "Linux: recv of 64 returns \"123\" with the descriptor"
    );
    assert_eq!(
        q.bound(0, 2),
        (2, false),
        "the record's byte is not among the first two"
    );
    assert_eq!(q.bound(0, 3), (3, true));
    assert_eq!(
        q.take_front_if_before(2),
        None,
        "a read that stopped before the record's byte takes none"
    );
    assert_eq!(q.take_front_if_before(3), Some(7));
    assert_eq!(q.bound(3, 64), (64, false));
}

#[test]
fn the_ring_costs_its_maker_what_the_abi_says() {
    // the kernel's entry is a handle's object and its rights: a few words
    assert!(RightsQ::<[u64; 3]>::cost() as u64 <= abi::limits::SOCKET_RIGHTS_BYTES);
}

/// OQ2: what a ring costs, with the kernel's own entry (`handle::Entry`: the object and the rights), is within what the maker is charged for it at creation (`SOCKET_RIGHTS_BYTES`,
/// a figure of the ABI that user space and the quota both see).
#[test]
fn the_charge_for_a_ring_covers_the_kernels_own_entry() {
    let cost = RightsQ::<kcore::handle::Entry>::cost() as u64;
    assert!(
        cost <= abi::limits::SOCKET_RIGHTS_BYTES,
        "a ring of the kernel's entries costs {cost} bytes, the maker is charged {}",
        abi::limits::SOCKET_RIGHTS_BYTES
    );
}
