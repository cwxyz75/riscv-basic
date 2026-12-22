//! STR1: the content size and the stream's byte calls against a byte vector (`Vmos::file_write_step`, `file_read_step`, `set_content_size_step`, the stream records).
//!
//! The reference is a `Vec<u8>` (the file's bytes up to its content size) and, for each of two streams of the one VMO, a seek offset. Random operations: a positional write
//! (possibly past the end: the gap reads zeros), an append, a positional read (short at the end), a `set_content_size` (a shrink forgets the bytes past it and a regrowth shows zeros
//! there, whatever the frames held), a write or a read through a stream's seek offset, and `stream_seek`. After each, the content size and every byte read equal the model's, and at the
//! end the whole file does. A second test runs the same on a VMO that cannot grow (a write is short at its end, and refused if none fits).
//!
//! Mutation checks (run by hand; each fails `a_file_matches_the_byte_vector_whatever_it_is_made_of`, the random model, and not only a dedicated test): (a) skip the zeroing of a growth
//! (`gap_cleared`); (b) adopt on the first size only; (c) `vmo_set_size` raises the content size.
mod common;
use common::{FakeMem, Rng, SEEDS};
use kcore::aspace::{ChildMode, FileAt, Put, VmoError, VmoRef, Vmos};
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
    /// ... and from one with RESIZE (review item 1): its write may grow a resizable VMO that has no granter.
    resize: bool,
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
            resize: true,
        }
    }
    /// A VMO of `depth` levels of private children (0: a plain VMO) whose bottom has `first` bytes of content: the root has `root_pages` pages of non-zero bytes (so that what a child shows of its
    /// parent past its content is not zeros), the children `pages` pages; the content size of a child is `first`, **not a whole number of pages** (STR18, U2). Returns the model's first bytes.
    fn nested(
        depth: u32,
        (pages, first): (u64, u64),
        resizable: bool,
        rng: &mut Rng,
    ) -> (W, Vec<u8>) {
        let mut w = W::born(
            if depth == 0 { pages } else { 8 },
            if depth == 0 { first } else { 8 * PAGE },
            resizable && depth == 0,
        );
        let root = data(
            rng,
            if depth == 0 {
                first as usize
            } else {
                (8 * PAGE) as usize
            },
        );
        w.vmos
            .write(&mut w.mm, &mut w.jobs, w.id.id, 0, &root)
            .unwrap();
        if depth == 0 {
            return (w, root);
        }
        let job = w.jobs.create(JobId::ROOT, Limits::UNLIMITED).unwrap();
        for d in 0..depth {
            w.vmos.reserve_n(2).unwrap();
            let c = w
                .vmos
                .child_prepare(
                    &mut w.jobs,
                    w.id.id,
                    0,
                    pages,
                    job,
                    ChildMode::Private,
                    w.vmos.host_uids(2),
                )
                .unwrap();
            w.vmos.child_born(c.id, first, 5);
            w.vmos
                .child_attach(&mut w.jobs, c.id, w.id.id, 0, pages, ChildMode::Private);
            w.id = c;
            if d + 1 == depth && resizable {
                w.vmos.set_resizable(c.id);
            }
        }
        (w, root[..first as usize].to_vec())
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
        at.set_rights(self.commit, self.resize);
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

/// What a run is made of: levels of private children under the root (0: a plain VMO), whether the VMO can be resized, whether the stream was made from a handle with RESIZE.
#[derive(Clone, Copy)]
struct Kind {
    depth: u32,
    resizable: bool,
    resize: bool,
}

fn run(seed: u64, kind: Kind) {
    let Kind {
        depth,
        resizable,
        resize,
    } = kind;
    let mut rng = Rng::new(seed);
    // (the VMO's size in pages now, which only a resizable one changes)
    let mut pages = if resizable { 2 } else { 6 };
    // (STR18: the VMO is made with `first` bytes of content, which a server then writes; there is no adoption: a growth reads zeros from the old end, the first one included. A child's `first` is
    // not a whole number of pages: its pages past it show its parent's non-zero bytes until a growth zeroes them)
    let first = 100 + rng.below(if depth == 0 { 3000 } else { 6 * PAGE - 200 });
    if depth > 0 {
        pages = first.div_ceil(PAGE).max(1) + u64::from(resizable);
    }
    let (mut w, initial) = W::nested(depth, (pages, first), resizable, &mut rng);
    w.resize = resize;
    let mut m = Model {
        bytes: initial,
        seek: [0; 2],
        cap: if resizable && resize {
            None
        } else {
            Some(pages * PAGE)
        },
    };
    assert_eq!(
        w.content(),
        first,
        "{seed}: the content size is what the VMO was made with"
    );
    assert!(!w.vmos.is_file_pager(w.id.id), "{seed}: no pager");
    let n0 = kcore::hold::HoldNodes::make(&mut w.nodes).unwrap();
    let n1 = kcore::hold::HoldNodes::make(&mut w.nodes).unwrap();
    let mut rec = kcore::hold::HoldNodes::make(&mut w.nodes).unwrap();
    let keys = [
        w.vmos.stream_new(w.id.id, (3, 0), (n0, &mut rec)).unwrap(),
        w.vmos.stream_new(w.id.id, (3, 0), (n1, &mut rec)).unwrap(),
    ];
    for step in 0..300 {
        let ctx = format!("seed {seed} step {step}");
        let top = if resizable && resize {
            40_000
        } else {
            pages * PAGE + 2000
        };
        match rng.below(10) {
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
                // (a shrink forgets the bytes past it, a growth shows zeros: the tail of the page the old end left is what the zeroing is for; `set_content_size` is the call of a
                // holder of RESIZE, whatever the stream's rights)
                let cap = if resizable { top } else { pages * PAGE };
                let to = rng.below(cap.min(top) + 1);
                m.bytes.resize(to as usize, 0);
                w.set_size(to).unwrap();
                if resizable {
                    pages = pages.max(to.div_ceil(PAGE));
                    if !resize {
                        m.cap = Some(pages * PAGE);
                    }
                }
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
            7 if resizable => {
                // (`vmo_set_size`: the pages change, the content size does not rise with them, and a shrink below it cuts it)
                let to = 1 + rng.below(12);
                w.vmos
                    .set_size(&mut w.mm, &mut w.jobs, w.id.id, to)
                    .unwrap();
                pages = to;
                m.bytes.truncate((to * PAGE) as usize);
                if !resize {
                    m.cap = Some(pages * PAGE);
                }
            }
            8 => {
                // (`vmo_write` by the server, anywhere in the pages: bytes past the content size are not the file's, and a later growth must not show them)
                let size = pages * PAGE;
                let off = rng.below(size);
                let mut d = rdata(&mut rng, 6000);
                d.truncate((size - off) as usize);
                w.vmos
                    .write(&mut w.mm, &mut w.jobs, w.id.id, off, &d)
                    .unwrap();
                let end = ((off as usize) + d.len()).min(m.bytes.len());
                if (off as usize) < end {
                    m.bytes[off as usize..end].copy_from_slice(&d[..end - off as usize]);
                }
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
        // (a stream's write that grows the VMO grew its pages too: the model follows)
        if resizable && resize {
            pages = pages.max((m.bytes.len() as u64).div_ceil(PAGE));
        }
        assert_eq!(w.content(), m.bytes.len() as u64, "{ctx}: the content size");
        assert_eq!(
            w.vmos.pages(w.id.id),
            Some(pages),
            "{ctx}: the size in pages"
        );
        assert!(
            w.content() <= pages * PAGE,
            "{ctx}: the content size is within the pages"
        );
    }
    let n = m.bytes.len();
    assert_eq!(w.read(0, n + 100), m.bytes, "seed {seed}: the whole file");
}

const KINDS: [(&str, Kind); 8] = [
    (
        "plain, grows",
        Kind {
            depth: 0,
            resizable: true,
            resize: true,
        },
    ),
    (
        "plain, fixed",
        Kind {
            depth: 0,
            resizable: false,
            resize: true,
        },
    ),
    (
        "plain, resizable, no RESIZE on the stream",
        Kind {
            depth: 0,
            resizable: true,
            resize: false,
        },
    ),
    (
        "child, fixed",
        Kind {
            depth: 1,
            resizable: false,
            resize: true,
        },
    ),
    (
        "child, grows",
        Kind {
            depth: 1,
            resizable: true,
            resize: true,
        },
    ),
    (
        "child of a child, fixed",
        Kind {
            depth: 2,
            resizable: false,
            resize: true,
        },
    ),
    (
        "child of a child, grows",
        Kind {
            depth: 2,
            resizable: true,
            resize: true,
        },
    ),
    (
        "child, resizable, no RESIZE on the stream",
        Kind {
            depth: 1,
            resizable: true,
            resize: false,
        },
    ),
];

#[test]
fn a_file_matches_the_byte_vector_whatever_it_is_made_of() {
    // (STR18, review item 4: plain VMOs and children of unaligned length, fixed and resizable, with and without RESIZE on the stream; with `vmo_set_size` and the server's `vmo_write` in the mix. Mutation
    // checks, by hand, each of which fails this test: (a) skip all the zeroing of a growth (`gap_cleared`); (b) adopt on the first size only; (c) `vmo_set_size` raises the content.)
    for (name, kind) in KINDS {
        for seed in 0..SEEDS {
            let _ = name;
            run(seed, kind);
        }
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
        resize: true,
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
        resize: true,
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

#[test]
fn a_stream_without_resize_grows_no_vmo_that_has_no_granter() {
    // (STR18, review item 1: a holder of WRITE alone must not spend the creator's quota on pages. The probe: a RESIZABLE VMO of one page, a stream made without RESIZE writes ten bytes at 50 pages.)
    let mut w = W::new(1, true);
    w.resize = false;
    w.set_size(0).unwrap();
    assert_eq!(
        w.write(Some(50 * PAGE), &[1u8; 10]),
        Err(VmoError::OutOfRange),
        "no byte of the write fits in the size the VMO has"
    );
    // (a write that starts inside takes the bytes that fit)
    assert_eq!(
        w.write(Some(0), &vec![2u8; 3 * PAGE as usize]).unwrap(),
        (PAGE as usize, 0)
    );
    assert_eq!(w.vmos.pages(w.id.id), Some(1), "no page was gained");
    assert_eq!(w.content(), PAGE);
    // (the same stream made from a handle with RESIZE grows it, charged to the creator)
    w.resize = true;
    assert_eq!(
        w.write(Some(50 * PAGE), &[1u8; 10]).unwrap(),
        (10, 50 * PAGE)
    );
    assert_eq!(w.vmos.pages(w.id.id), Some(51));
}

#[test]
fn a_refused_write_leaves_a_reserve_vmo_as_it_was() {
    // (review item 1, the RESERVE variant: a stream without COMMIT is refused `NotCommitted` and the VMO is not grown by the write, with or without RESIZE; with neither it takes no byte either)
    let mut jobs = Jobs::new();
    let job = jobs.create(JobId::ROOT, Limits::UNLIMITED).unwrap();
    let mut vmos = Vmos::new();
    vmos.reserve_one().unwrap();
    let id = vmos
        .create_with(&mut jobs, 4, job, true, vmos.host_uids(1))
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
        resize: false,
    };
    w.set_size(0).unwrap();
    for resize in [false, true] {
        w.resize = resize;
        assert!(w.write(Some(0), &vec![1u8; 100 * PAGE as usize]).is_err());
        assert!(w.write(Some(99 * PAGE), &[1u8; 10]).is_err());
        assert_eq!(
            w.vmos.pages(w.id.id),
            Some(4),
            "resize {resize}: the VMO was not grown"
        );
        assert_eq!(w.vmos.committed_pages(w.id.id), Some(0));
        assert_eq!(w.content(), 0);
    }
    // (with COMMIT and RESIZE it is the stream's right to grow and commit what it writes)
    w.commit = true;
    assert_eq!(
        w.write(Some(0), &vec![1u8; 6 * PAGE as usize]).unwrap().0,
        6 * PAGE as usize
    );
    assert_eq!(w.vmos.pages(w.id.id), Some(6));
}
