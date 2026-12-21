//! STR1: the content size and the stream's byte calls against a byte vector (`Vmos::file_write_step`, `file_read_step`, `set_content_size_step`, the stream records).
//!
//! The reference is a `Vec<u8>` (the file's bytes up to its content size) and, for each of two streams of the one VMO, a seek offset. Random operations: a positional write
//! (possibly past the end: the gap reads zeros), an append, a positional read (short at the end), a `set_content_size` (a shrink forgets the bytes past it and a regrowth shows zeros
//! there, whatever the frames held), a write or a read through a stream's seek offset, and `stream_seek`. After each, the content size and every byte read equal the model's, and at the
//! end the whole file does. A second test runs the same on a VMO that cannot grow (a write is short at its end, and refused if none fits).
//!
//! Mutation check (run by hand, result in the PR): skip the zeroing of `[old, end of its page)` in `set_content_size_step` (`gap_cleared`): the regrowth case fails.
mod common;
use common::{FakeMem, Rng, SEEDS};
use kcore::aspace::{FileAt, Put, VmoError, VmoRef, Vmos};
use kcore::frame::FrameDb;
use kcore::job::{JobId, Jobs, Limits};
use kcore::Mm;

const PAGE: u64 = 4096;

struct W {
    mm: Mm<FakeMem>,
    vmos: Vmos,
    jobs: Jobs,
    id: VmoRef,
    /// The hold nodes the records are given (a host test of the byte calls has no donation graph: `UnlinkedNodes`' numbers, none the same).
    nodes: kcore::hold::UnlinkedNodes,
    /// The stream the writes go through was made from a handle with COMMIT (STR18, item 11).
    commit: bool,
}

impl W {
    fn new(pages: u64, resizable: bool) -> W {
        W::born(pages, pages * PAGE, resizable)
    }
    /// A VMO of `pages` pages made with `content` bytes (STR18, U2: the content size is what it is made with, not rounded).
    fn born(pages: u64, content: u64, resizable: bool) -> W {
        let mut jobs = Jobs::new();
        let job = jobs.create(JobId::ROOT, Limits::UNLIMITED).unwrap();
        let mut vmos = Vmos::new();
        vmos.reserve_one().unwrap();
        let id = vmos
            .create_born(
                &mut jobs,
                (pages, content, 5),
                (job, false),
                vmos.host_uids(1),
            )
            .unwrap();
        if resizable {
            vmos.set_resizable(id.id);
        }
        W {
            mm: Mm {
                db: FrameDb::new(4000, 60_000),
                mem: FakeMem::default(),
            },
            vmos,
            jobs,
            id,
            nodes: Default::default(),
            commit: false,
        }
    }
    fn set_size(&mut self, bytes: u64) -> Result<(), VmoError> {
        let mut at = FileAt::NEW;
        loop {
            if self.vmos.set_content_size_step(
                &mut self.mm,
                &mut self.jobs,
                self.id.id,
                bytes,
                7,
                &mut at,
            )? {
                return Ok(());
            }
        }
    }
    fn write(&mut self, off: Option<u64>, data: &[u8]) -> Result<(usize, u64), VmoError> {
        let mut at = FileAt::NEW;
        at.set_commit(self.commit);
        loop {
            if let Some(x) = self.vmos.file_write_step(
                &mut self.mm,
                &mut self.jobs,
                self.id.id,
                Put {
                    off,
                    data,
                    now: 9,
                    more: 0,
                },
                &mut at,
            )? {
                return Ok(x);
            }
        }
    }
    fn read(&mut self, off: u64, n: usize) -> Vec<u8> {
        let mut at = FileAt::NEW;
        let mut out = vec![0xeeu8; n];
        loop {
            if let Some(got) = self
                .vmos
                .file_read_step(&mut self.mm, self.id.id, off, &mut out, &mut at)
                .unwrap()
            {
                out.truncate(got);
                return out;
            }
        }
    }
    fn content(&self) -> u64 {
        self.vmos.file_content(self.id.id).unwrap().0
    }
}

/// The reference: the file's bytes and each stream's offset.
struct Model {
    bytes: Vec<u8>,
    seek: [u64; 2],
    cap: Option<u64>,
}

impl Model {
    fn write_at(&mut self, off: u64, data: &[u8]) -> usize {
        let n = match self.cap {
            Some(cap) => (cap.saturating_sub(off)).min(data.len() as u64) as usize,
            None => data.len(),
        };
        if n == 0 {
            return 0;
        }
        let end = off as usize + n;
        if self.bytes.len() < end {
            self.bytes.resize(end, 0);
        }
        self.bytes[off as usize..end].copy_from_slice(&data[..n]);
        n
    }
    fn read_at(&self, off: u64, n: usize) -> Vec<u8> {
        let from = (off as usize).min(self.bytes.len());
        let to = (off as usize + n).min(self.bytes.len());
        self.bytes[from..to].to_vec()
    }
}

fn data(rng: &mut Rng, n: usize) -> Vec<u8> {
    (0..n).map(|_| 1 + rng.below(255) as u8).collect()
}

fn rdata(rng: &mut Rng, max: u64) -> Vec<u8> {
    let n = 1 + rng.below(max) as usize;
    data(rng, n)
}

fn run(seed: u64, resizable: bool) {
    let mut rng = Rng::new(seed);
    let pages = if resizable { 2 } else { 6 };
    // (STR18: the VMO is made with `first` bytes of content, which a server then writes; there is no adoption: a growth reads zeros from the old end, the first one included)
    let first = 100 + rng.below(3000);
    let mut w = W::born(pages, first, resizable);
    let initial = data(&mut rng, first as usize);
    w.vmos
        .write(&mut w.mm, &mut w.jobs, w.id.id, 0, &initial)
        .unwrap();
    let mut m = Model {
        bytes: initial,
        seek: [0; 2],
        cap: if resizable { None } else { Some(pages * PAGE) },
    };
    assert_eq!(
        w.content(),
        first,
        "{seed}: the content size is what the VMO was made with"
    );
    let n0 = kcore::hold::HoldNodes::make(&mut w.nodes).unwrap();
    let n1 = kcore::hold::HoldNodes::make(&mut w.nodes).unwrap();
    let mut rec = kcore::hold::HoldNodes::make(&mut w.nodes).unwrap();
    let keys = [
        w.vmos.stream_new(w.id.id, (3, 0), (n0, &mut rec)).unwrap(),
        w.vmos.stream_new(w.id.id, (3, 0), (n1, &mut rec)).unwrap(),
    ];
    for step in 0..300 {
        let ctx = format!("seed {seed} step {step}");
        let top = if resizable {
            40_000
        } else {
            pages * PAGE + 2000
        };
        match rng.below(8) {
            0 | 1 => {
                let off = rng.below(top);
                let d = rdata(&mut rng, 9000);
                let want = m.write_at(off, &d);
                let r = w.write(Some(off), &d);
                match (want, r) {
                    (0, Err(VmoError::OutOfRange)) => {}
                    (n, Ok((got, at))) => {
                        assert_eq!((got, at), (n, off), "{ctx}: write at {off}");
                    }
                    (n, r) => panic!("{ctx}: write at {off}: model {n}, store {r:?}"),
                }
            }
            2 => {
                let d = rdata(&mut rng, 5000);
                let at = m.bytes.len() as u64;
                let want = m.write_at(at, &d);
                match (want, w.write(None, &d)) {
                    (0, Err(VmoError::OutOfRange)) => {}
                    (n, Ok((got, a))) => assert_eq!((got, a), (n, at), "{ctx}: append"),
                    (n, r) => panic!("{ctx}: append: model {n}, store {r:?}"),
                }
            }
            3 => {
                let off = rng.below(top);
                let n = 1 + rng.below(9000) as usize;
                assert_eq!(
                    w.read(off, n),
                    m.read_at(off, n),
                    "{ctx}: read at {off} of {n}"
                );
            }
            4 => {
                // (a shrink forgets the bytes past it, a growth shows zeros: the tail of the page the old end left is what the zeroing is for)
                let cap = m.cap.unwrap_or(top);
                let to = rng.below(cap.min(top) + 1);
                if m.cap.is_some() && to > m.cap.unwrap() {
                    continue;
                }
                m.bytes.resize(to as usize, 0);
                w.set_size(to).unwrap();
            }
            5 => {
                // (a write through stream `s`'s offset)
                let s = rng.below(2) as usize;
                let pos = m.seek[s];
                let d = rdata(&mut rng, 3000);
                let want = m.write_at(pos, &d);
                match w.write(Some(pos), &d) {
                    Ok((got, _)) => {
                        assert_eq!(got, want, "{ctx}: stream write");
                        m.seek[s] = pos + got as u64;
                        w.vmos.stream_set_seek(w.id.id, keys[s], m.seek[s]);
                    }
                    Err(VmoError::OutOfRange) => assert_eq!(want, 0, "{ctx}"),
                    Err(e) => panic!("{ctx}: {e:?}"),
                }
            }
            6 => {
                let s = rng.below(2) as usize;
                let n = 1 + rng.below(4000) as usize;
                let want = m.read_at(m.seek[s], n);
                let (_, seek, _) = w.vmos.stream_view(w.id.id, keys[s]).unwrap();
                assert_eq!(seek, m.seek[s], "{ctx}: the stream's offset");
                let got = w.read(seek, n);
                assert_eq!(got, want, "{ctx}: stream read");
                m.seek[s] += got.len() as u64;
                w.vmos.stream_set_seek(w.id.id, keys[s], m.seek[s]);
            }
            _ => {
                let s = rng.below(2) as usize;
                let whence = rng.below(3);
                let delta = rng.below(2000) as i64 - 1000;
                let base = [0, m.seek[s], m.bytes.len() as u64][whence as usize] as i64;
                let r = w.vmos.stream_seek(w.id.id, keys[s], whence, delta);
                if base + delta < 0 {
                    assert!(r.is_err(), "{ctx}: a position below 0");
                } else {
                    assert_eq!(r.unwrap(), (base + delta) as u64, "{ctx}: seek");
                    m.seek[s] = (base + delta) as u64;
                }
            }
        }
        assert_eq!(w.content(), m.bytes.len() as u64, "{ctx}: the content size");
    }
    let n = m.bytes.len();
    assert_eq!(w.read(0, n + 100), m.bytes, "seed {seed}: the whole file");
}

#[test]
fn a_file_that_grows_matches_the_byte_vector() {
    for seed in 0..SEEDS {
        run(seed, true);
    }
}

#[test]
fn a_file_that_cannot_grow_is_short_at_its_end() {
    for seed in 0..SEEDS {
        run(seed, false);
    }
}

#[test]
fn a_regrown_file_shows_zeros_in_the_tail_of_its_old_last_page() {
    let mut w = W::new(2, true);
    w.vmos
        .write(&mut w.mm, &mut w.jobs, w.id.id, 0, &[0xaa; 5000])
        .unwrap();
    w.set_size(5000).unwrap();
    w.set_size(10).unwrap();
    w.set_size(6000).unwrap();
    let got = w.read(0, 6000);
    assert_eq!(&got[..10], &[0xaa; 10]);
    assert!(
        got[10..].iter().all(|&b| b == 0),
        "the bytes the shrink forgot read as zeros"
    );
}

#[test]
fn a_write_into_a_reserve_vmo_commits_the_pages_it_covers() {
    let mut jobs = Jobs::new();
    let job = jobs.create(JobId::ROOT, Limits::UNLIMITED).unwrap();
    let mut vmos = Vmos::new();
    vmos.reserve_one().unwrap();
    let id = vmos
        .create_with(&mut jobs, 4, job, true, vmos.host_uids(1))
        .unwrap();
    let mut w = W {
        mm: Mm {
            db: FrameDb::new(4000, 60_000),
            mem: FakeMem::default(),
        },
        vmos,
        jobs,
        id,
        nodes: Default::default(),
        commit: false,
    };
    w.set_size(0).unwrap();
    // (STR18, item 11, OD445: a stream made without COMMIT commits and charges nothing: the write ends at the first page nobody committed, as `vmo_write` does)
    assert_eq!(w.write(None, &[7u8; 6000]), Err(VmoError::NotCommitted));
    assert_eq!(w.vmos.committed_pages(w.id.id), Some(0));
    assert_eq!(w.content(), 0, "nothing was written");
    // (made from a handle with COMMIT, the write commits the pages it covers)
    w.commit = true;
    let (n, at) = w.write(None, &[7u8; 6000]).unwrap();
    assert_eq!((n, at), (6000, 0));
    assert_eq!(w.read(0, 6000), vec![7u8; 6000]);
    assert_eq!(w.vmos.committed_pages(w.id.id), Some(2));
}

#[test]
fn a_shrink_between_the_sections_of_a_gap_leaves_no_old_byte_to_reappear() {
    // (a growth whose gap is cleared in several sections, and a shrink in between: the cursor of the first is thrown away)
    let mut w = W::new(64, true);
    w.vmos
        .write(
            &mut w.mm,
            &mut w.jobs,
            w.id.id,
            0,
            &vec![0xaa; 40 * PAGE as usize],
        )
        .unwrap();
    w.set_size(40 * PAGE).unwrap();
    w.set_size(PAGE).unwrap();
    // (a regrowth: everything past the first page reads zero, whatever the frames held)
    w.set_size(60 * PAGE).unwrap();
    let got = w.read(0, 60 * PAGE as usize);
    assert!(got[..PAGE as usize].iter().all(|&b| b == 0xaa));
    assert!(got[PAGE as usize..].iter().all(|&b| b == 0));
}

#[test]
fn a_shrink_and_a_regrowth_to_the_same_size_between_the_sections_of_a_gap_leaves_no_old_byte() {
    // (a growth from `a` whose gap is cleared over several sections, and between two of them the size goes up, bytes are stored past `a`, and it comes back to `a`: the content size is
    // `a` again, and only the generation says the cursor is stale)
    let a = 10 * PAGE;
    let mut w = W::new(100, true);
    w.vmos
        .write(
            &mut w.mm,
            &mut w.jobs,
            w.id.id,
            0,
            &vec![0xaa; 100 * PAGE as usize],
        )
        .unwrap();
    w.set_size(a).unwrap();
    let mut at = FileAt::NEW;
    let done = w
        .vmos
        .set_content_size_step(&mut w.mm, &mut w.jobs, w.id.id, 100 * PAGE, 7, &mut at)
        .unwrap();
    assert!(!done, "the gap is more than a section's budget");
    w.set_size(30 * PAGE).unwrap();
    w.vmos
        .write(
            &mut w.mm,
            &mut w.jobs,
            w.id.id,
            a,
            &vec![0xbb; 20 * PAGE as usize],
        )
        .unwrap();
    w.set_size(a).unwrap();
    while !w
        .vmos
        .set_content_size_step(&mut w.mm, &mut w.jobs, w.id.id, 100 * PAGE, 7, &mut at)
        .unwrap()
    {}
    let got = w.read(0, 100 * PAGE as usize);
    assert!(got[..a as usize].iter().all(|&b| b == 0xaa));
    assert!(
        got[a as usize..].iter().all(|&b| b == 0),
        "the bytes stored past the old end while the growth was under way read as zeros"
    );
}

#[test]
fn a_growth_past_the_jobs_pages_is_a_quota_refusal_that_changes_nothing() {
    let mut jobs = Jobs::new();
    let job = jobs
        .create(
            JobId::ROOT,
            Limits {
                pages: 3,
                ..Limits::UNLIMITED
            },
        )
        .unwrap();
    let mut vmos = Vmos::new();
    vmos.reserve_one().unwrap();
    let id = vmos
        .create_in(&mut jobs, 1, job, vmos.host_uids(1))
        .unwrap();
    vmos.set_resizable(id.id);
    let mut w = W {
        mm: Mm {
            db: FrameDb::new(4000, 60_000),
            mem: FakeMem::default(),
        },
        vmos,
        jobs,
        id,
        nodes: Default::default(),
        commit: false,
    };
    w.set_size(10).unwrap();
    assert_eq!(w.set_size(8 * PAGE), Err(VmoError::Quota));
    assert_eq!(
        w.write(Some(0), &vec![1u8; 8 * PAGE as usize]).unwrap_err(),
        VmoError::Quota
    );
    assert_eq!(w.vmos.file_content(w.id.id).map(|c| c.0), Some(10));
    // (what fits is still written)
    assert_eq!(w.write(Some(0), &[1u8; 100]).unwrap().0, 100);
}

#[test]
fn a_first_growth_of_the_content_reads_zeros_there_is_no_adoption() {
    // (STR18, U4: a VMO made with 100 bytes, then written 4000 bytes past that by the server's own `vmo_write`: saying how long it is now **does not adopt** them. The growth zeroes from the old end.
    // Mutation check (a), by hand: keep adoption for the first size and this fails.)
    let mut w = W::born(2, 100, true);
    w.vmos
        .write(&mut w.mm, &mut w.jobs, w.id.id, 0, &[0xaa; 4000])
        .unwrap();
    assert_eq!(w.content(), 100);
    w.set_size(3000).unwrap();
    let got = w.read(0, 3000);
    assert!(got[..100].iter().all(|&b| b == 0xaa));
    assert!(
        got[100..].iter().all(|&b| b == 0),
        "the bytes written past the content size read as zeros once it grows"
    );
}

#[test]
fn vmo_set_size_does_not_raise_the_content_and_a_shrink_below_it_cuts_it() {
    // (STR18, item 4. Mutation check (b), by hand: let `vmo_set_size` raise the content and the length check fails.)
    let mut w = W::born(2, 5000, true);
    w.vmos.set_size(&mut w.mm, &mut w.jobs, w.id.id, 6).unwrap();
    assert_eq!(
        w.content(),
        5000,
        "a growth of the pages is not a growth of the content"
    );
    w.vmos.set_size(&mut w.mm, &mut w.jobs, w.id.id, 1).unwrap();
    assert_eq!(w.content(), PAGE, "a shrink below the content cuts it");
}
