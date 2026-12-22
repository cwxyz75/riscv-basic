//! STR26 (OD451): the control flow of a stream write over the real gates of `kcore`, with writers, a pager and a hold, run in random interleavings. A write **looks at the whole of itself for leave before its first
//! byte** (`Vmos::file_look_step`), **lets go of the append hold to wait for the pager** and begins again, **never waits for the pager once a byte has moved**, and remembers a refusal. The model is the driver the
//! kernel's `write_call` is (`kernel/src/user/stream.rs`), written over `file_write_step` and `file_look_step` themselves, with the hold as a plain owner and queue (its own model is `hold_model.rs`), so what is
//! checked is the logic of the rounds: after any mix of grants of random sizes, refusals and revokes,
//!
//! * an append that returns its full length is **one piece** (its bytes are contiguous and no other writer's byte is inside them), and so is one that returns short, as far as it went;
//! * the file is exactly the pieces: its length is the sum of what the writers returned, and no byte of a writer is left outside its piece;
//! * with grants only (no refusal, no revoke) every writer returns its full length, whatever the sizes of the grants;
//! * a writer that waits for a grant holds nothing: whenever one waits, the append hold is free or another's;
//! * `content <= limit` (ST4) after every step.
//!
//! **Mutation check** (the second test): look at the first chunk only (`Mode::FirstChunk`), as a write that asked for leave one chunk at a time would: with grants only, a large append is cut short where the grant ends, and
//! the first property fails; the test asserts that it does.
mod common;
use common::{FakeMem, Rng, SEEDS};
use kcore::aspace::{FileAt, Look, Put, VmoError, VmoRef, Vmos};
use kcore::frame::FrameDb;
use kcore::job::{JobId, Jobs, Limits};
use kcore::object::ObjId;
use kcore::Mm;
use std::collections::VecDeque;

const PAGE: u64 = 4096;
/// The chunk of the model (the kernel's is 64 KiB): odd, so that chunks end in the middle of pages.
const CHUNK: usize = 3 * 4096 - 17;

struct World {
    mm: Mm<FakeMem>,
    vmos: Vmos,
    jobs: Jobs,
    id: VmoRef,
}

impl World {
    fn new() -> World {
        let mut jobs = Jobs::new();
        let job = jobs.create(JobId::ROOT, Limits::UNLIMITED).unwrap();
        let mut vmos = Vmos::new();
        vmos.reserve_one().unwrap();
        let id = vmos
            .create_in(&mut jobs, 4, job, vmos.host_uids(1))
            .unwrap();
        vmos.set_resizable(id.id);
        let mut w = World {
            mm: Mm {
                db: FrameDb::new(40_000, 600_000),
                mem: FakeMem::default(),
            },
            vmos,
            jobs,
            id,
        };
        let mut at = FileAt::NEW;
        while !w
            .vmos
            .set_content_size_step(&mut w.mm, &mut w.jobs, w.id.id, 0, 7, &mut at)
            .unwrap()
        {}
        w.vmos
            .attach_grants(w.id.id, (1, ObjId::NONE), (77, &mut 1))
            .unwrap();
        w
    }
    fn content(&self) -> u64 {
        self.vmos.file_content(self.id.id).unwrap().0
    }
    fn limit(&self) -> u64 {
        self.vmos.file_limit(self.id.id).unwrap()
    }
    /// One chunk of an append, all its sections.
    fn chunk(&mut self, data: &[u8], more: u64, at: &mut FileAt) -> Result<(usize, u64), VmoError> {
        loop {
            if let Some(x) = self.vmos.file_write_step(
                &mut self.mm,
                &mut self.jobs,
                self.id.id,
                Put {
                    off: None,
                    data,
                    now: 9,
                    more,
                },
                at,
            )? {
                return Ok(x);
            }
        }
    }
    fn bytes(&mut self) -> Vec<u8> {
        let n = self.content() as usize;
        let mut out = vec![0u8; n];
        let mut at = FileAt::NEW;
        loop {
            if let Some(got) = self
                .vmos
                .file_read_step(&mut self.mm, self.id.id, 0, &mut out, &mut at)
                .unwrap()
            {
                out.truncate(got);
                return out;
            }
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Mode {
    /// The look is at the whole write (the kernel's).
    Whole,
    /// The mutation: the look is at the first chunk only.
    FirstChunk,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Phase {
    /// Not begun, or begun again: it asks for the append hold.
    Begin,
    /// In the hold's queue.
    Queued,
    /// Has the hold, has moved nothing: the look.
    Looking,
    /// Has the hold: the chunks.
    Chunks,
    /// Let go of the hold and asked the pager for pages `[from, to)`: waits holding nothing.
    Waiting(u32, u32),
    Done,
}

struct Writer {
    tag: u8,
    total: usize,
    phase: Phase,
    moved: usize,
    /// The pager refused (an earlier round of this call): what the limit holds is written, and the call ends short.
    denied: bool,
    look: FileAt,
    /// The pieces the chunks made: (where, how many).
    pieces: Vec<(u64, usize)>,
    /// What the call returned: the count, or `None` for the pager's status (nothing written).
    result: Option<Option<usize>>,
}

struct Run {
    w: World,
    writers: Vec<Writer>,
    owner: Option<usize>,
    queue: VecDeque<usize>,
    mode: Mode,
    steps: usize,
}

fn client() -> FileAt {
    let mut at = FileAt::NEW;
    at.set_view(true);
    at
}

impl Run {
    fn release(&mut self, i: usize) {
        assert_eq!(self.owner, Some(i), "a writer lets go of a hold it has");
        self.owner = self.queue.pop_front();
        if let Some(n) = self.owner {
            self.writers[n].phase = Phase::Looking;
        }
    }

    fn finish(&mut self, i: usize, result: Option<usize>) {
        self.release(i);
        self.writers[i].phase = Phase::Done;
        self.writers[i].result = Some(result);
    }

    /// A writer that is not done and not waiting for the pager or the hold.
    fn runnable(&self, i: usize) -> bool {
        matches!(
            self.writers[i].phase,
            Phase::Begin | Phase::Looking | Phase::Chunks
        )
    }

    fn step(&mut self, i: usize) {
        self.steps += 1;
        match self.writers[i].phase {
            Phase::Begin => {
                if self.owner.is_none() {
                    self.owner = Some(i);
                    self.writers[i].phase = Phase::Looking;
                } else {
                    self.queue.push_back(i);
                    self.writers[i].phase = Phase::Queued;
                }
            }
            Phase::Looking => self.look_step(i),
            Phase::Chunks => self.chunk_step(i),
            Phase::Queued | Phase::Waiting(..) | Phase::Done => unreachable!("not runnable"),
        }
    }

    fn look_step(&mut self, i: usize) {
        let (total, denied) = (self.writers[i].total, self.writers[i].denied);
        // (a write of one chunk is looked at by its chunk; a refusal given already is the chunks' to apply)
        if total <= CHUNK || denied {
            self.writers[i].phase = Phase::Chunks;
            return;
        }
        let len = match self.mode {
            Mode::Whole => total,
            Mode::FirstChunk => CHUNK,
        };
        let content = self.w.content();
        let look = self.w.vmos.file_look_step(
            self.w.id.id,
            (content, len as u64),
            &mut self.writers[i].look,
        );
        match look {
            Ok(None) => {}
            Ok(Some(Look::Leave)) => self.writers[i].phase = Phase::Chunks,
            Ok(Some(Look::Ask)) => {
                let (from, to) = self.writers[i].look.grant_pages();
                self.release(i);
                self.writers[i].phase = Phase::Waiting(from, to);
            }
            Err(e) => panic!("the look: {e:?}"),
        }
    }

    fn chunk_step(&mut self, i: usize) {
        let (moved, total, denied, tag) = {
            let x = &self.writers[i];
            (x.moved, x.total, x.denied, x.tag)
        };
        let n = (total - moved).min(CHUNK);
        let data = vec![tag; n];
        let mut at = client();
        if denied {
            at.deny_grant();
        }
        let more = (total - moved - n) as u64;
        match self.w.chunk(&data, more, &mut at) {
            Ok((wrote, wrote_at)) => {
                let x = &mut self.writers[i];
                x.moved += wrote;
                x.pieces.push((wrote_at, wrote));
                if wrote < n || x.moved == total {
                    let m = x.moved;
                    self.finish(i, Some(m));
                }
            }
            Err(VmoError::NeedGrant) => {
                if moved > 0 {
                    // (after the first byte a write never waits for the pager: it ends short)
                    self.finish(i, Some(moved));
                } else if denied {
                    self.finish(i, None);
                } else {
                    let (from, to) = at.grant_pages();
                    self.release(i);
                    self.writers[i].phase = Phase::Waiting(from, to);
                }
            }
            Err(e) => panic!("a chunk: {e:?}"),
        }
    }
}

/// What the pager does between two steps of the writers.
fn server(run: &mut Run, rng: &mut Rng, refuse_and_revoke: bool, hurry: bool) {
    let limit = run.w.limit();
    let waiting: Vec<usize> = (0..run.writers.len())
        .filter(|&i| matches!(run.writers[i].phase, Phase::Waiting(..)))
        .collect();
    let pick = rng.below(if refuse_and_revoke { 8 } else { 3 });
    match pick {
        // (a grant of random size, from the limit or from a page below it)
        0..=2 => {
            let back = rng.below(2) * PAGE;
            let offset = limit.saturating_sub(back) / PAGE * PAGE;
            let len = if hurry {
                64 * 1024 * 1024
            } else {
                (1 + rng.below(6)) * PAGE
            };
            run.w.vmos.grant_raise(run.w.id.id, 1, offset, len).unwrap();
        }
        // (a refusal of what a writer asked for)
        3..=4 if !waiting.is_empty() => {
            let i = waiting[rng.below(waiting.len() as u64) as usize];
            run.writers[i].denied = true;
            run.writers[i].phase = Phase::Begin;
        }
        // (the pager takes back what is unused above the content)
        5..=6 => {
            let floor = limit.min(run.w.content().div_ceil(PAGE) * PAGE);
            let to = floor + rng.below(3) * PAGE;
            let _ = run.w.vmos.grant_revoke(
                run.w.id.id,
                1,
                (to.min(limit), limit - to.min(limit) + PAGE),
            );
        }
        _ => {}
    }
    // (a grant that covers the page a writer waits at wakes it: it begins again)
    let limit = run.w.limit();
    for i in waiting {
        if let Phase::Waiting(from, _) = run.writers[i].phase {
            if u64::from(from) * PAGE < limit {
                run.writers[i].phase = Phase::Begin;
            }
        }
    }
}

fn one(seed: u64, mode: Mode, refuse_and_revoke: bool) -> Result<(), String> {
    let mut rng = Rng::new(seed);
    let n = 2 + rng.below(3) as usize;
    let writers = (0..n)
        .map(|k| Writer {
            tag: 1 + k as u8,
            // (sizes from a few bytes to many chunks)
            total: match rng.below(4) {
                0 => 1 + rng.below(200) as usize,
                1 => 1 + rng.below(CHUNK as u64) as usize,
                _ => CHUNK + 1 + rng.below(6 * CHUNK as u64) as usize,
            },
            phase: Phase::Begin,
            moved: 0,
            denied: false,
            look: FileAt::NEW,
            pieces: Vec::new(),
            result: None,
        })
        .collect();
    let mut at0 = FileAt::NEW;
    at0.set_view(true);
    let mut run = Run {
        w: World::new(),
        writers,
        owner: None,
        queue: VecDeque::new(),
        mode,
        steps: 0,
    };
    for w in &mut run.writers {
        w.look.set_view(true);
    }
    let ctx = |s: &str| format!("seed {seed} {mode:?}: {s}");
    while run.writers.iter().any(|w| w.phase != Phase::Done) {
        if run.steps > 20_000 {
            return Err(ctx("it does not end"));
        }
        let ready: Vec<usize> = (0..run.writers.len())
            .filter(|&i| run.runnable(i))
            .collect();
        // (the pager answers sometimes, and always when nobody can go on; after many steps it grants everything)
        let hurry = run.steps > 300;
        if ready.is_empty() || rng.below(4) == 0 {
            server(&mut run, &mut rng, refuse_and_revoke && !hurry, hurry);
            run.steps += 1;
            continue;
        }
        let i = ready[rng.below(ready.len() as u64) as usize];
        run.step(i);
        // (ST4)
        if run.w.content() > run.w.limit() {
            return Err(ctx("content passed the limit"));
        }
        // (a writer that waits for the pager holds nothing)
        for (k, w) in run.writers.iter().enumerate() {
            if matches!(w.phase, Phase::Waiting(..)) && run.owner == Some(k) {
                return Err(ctx("a writer holds the hold while it waits for the pager"));
            }
        }
    }
    // the pieces
    let bytes = run.w.bytes();
    let mut total = 0usize;
    for w in &run.writers {
        let moved = match w.result {
            Some(Some(m)) => m,
            Some(None) => 0,
            None => return Err(ctx("a writer did not end")),
        };
        total += moved;
        if !refuse_and_revoke && moved != w.total {
            return Err(ctx(&format!(
                "writer {} returned {moved} of {} with grants only",
                w.tag, w.total
            )));
        }
        if w.result == Some(None) && moved != 0 {
            return Err(ctx("a refused write moved bytes"));
        }
        let sum: usize = w.pieces.iter().map(|p| p.1).sum();
        if sum != moved {
            return Err(ctx("the pieces are not the count"));
        }
        // contiguous
        for pair in w.pieces.windows(2) {
            if pair[0].0 + pair[0].1 as u64 != pair[1].0 {
                return Err(ctx(&format!(
                    "writer {}'s pieces are not adjacent: {:?}",
                    w.tag, w.pieces
                )));
            }
        }
        // its bytes are exactly its piece
        let count = bytes.iter().filter(|&&b| b == w.tag).count();
        if count != moved {
            return Err(ctx(&format!(
                "writer {} has {count} bytes in the file and returned {moved}",
                w.tag
            )));
        }
        if let Some(first) = w.pieces.first() {
            let from = first.0 as usize;
            if !bytes[from..from + moved].iter().all(|&b| b == w.tag) {
                return Err(ctx(&format!(
                    "writer {}'s piece has another writer's bytes inside",
                    w.tag
                )));
            }
        }
    }
    if bytes.len() != total {
        return Err(ctx("the file is not the sum of the pieces"));
    }
    Ok(())
}

#[test]
fn an_append_that_returns_its_full_length_is_one_piece_with_grants_of_random_sizes() {
    for seed in 0..SEEDS {
        if let Err(e) = one(seed, Mode::Whole, false) {
            panic!("{e}");
        }
    }
}

#[test]
fn every_append_is_one_piece_as_far_as_it_went_with_refusals_and_revokes() {
    for seed in 0..SEEDS {
        if let Err(e) = one(seed, Mode::Whole, true) {
            panic!("{e}");
        }
    }
}

/// The mutation check: a look at the first chunk only. A large append then writes its first chunks, finds no leave for a later one, and ends short where the grant ended: with grants only, some run returns less than
/// it was asked to write (and none of the other properties may be what fails it: the pieces stay whole).
#[test]
fn looking_at_the_first_chunk_only_ends_large_appends_short() {
    let failures: Vec<String> = (0..SEEDS)
        .filter_map(|seed| one(seed, Mode::FirstChunk, false).err())
        .collect();
    assert!(
        !failures.is_empty(),
        "the mutation went unseen: every large append was whole"
    );
    assert!(
        failures.iter().all(|f| f.contains("with grants only")),
        "the mutation broke something else: {failures:?}"
    );
}
