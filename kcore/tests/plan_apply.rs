//! VID4 (OD418 (3), the plan/apply split): a write or commit is **planned** a slice at a time (`write_step`, `commit_step`) and **applied** in the section where the plan ended, and a
//! change to the family between two slices must never be applied over: the shape counter throws the plan away and it begins again (after two restarts, one hold). A deterministic
//! interleaving harness, as `chain_slices.rs`'s: the call is stopped after slice 1 or 2, **one mover** changes the family, the call goes on, and the family it leaves must be what
//! the unsliced call leaves of the family **as the mover left it** (the control: the mover first, the call in one hold): every node's `Shows` and bytes for every page, the free frames and
//! the nodes alive, and `audit_families`. The movers: a COW insert in a node the plan passed; a decommit of its page; a SNAPSHOT of a node on the chain; a merge (the close of a hidden node's other
//! child); a new reader of a planned takeover's frame; a swap-out of that frame; a decommit of it; and a family that keeps changing (two restarts, then one hold, with a step cap).
//!
//! Mutation checks (run by hand, results in the PR): skip `PlanAt::sync`'s discard (a stale plan is applied), take the bump out of `place` (a new child under a hidden node does not void a planned
//! takeover), set `RESTARTS_BEFORE_ONE_HOLD` high (the step cap trips), put the RESERVE charge back in the plan (the ledger check, `reserve_charge_is_made_at_the_apply`).
mod common;
use common::FakeMem;
use kcore::aspace::{ChildMode, PlanAt, Shows, VmoRef, Vmos};
use kcore::frame::FrameDb;
use kcore::job::{JobId, Jobs, Limits};
use kcore::Mm;

const PAGE: u64 = 4096;
/// The chain's length: three slices of the budget.
const N: usize = 300;
const PAGES: u64 = 4;
/// The slice boundaries a mover is tried after: inside the first page's climb (three slices), and after the first pages are planned (their plan is what a mover can make stale).
const STOPS: [u64; 6] = [1, 2, 3, 4, 6, 9];
/// The same, for the families whose call ends in a few sections.
const FEW: [u64; 2] = [1, 2];

struct W {
    mm: Mm<FakeMem>,
    vmos: Vmos,
    jobs: Jobs,
    job: JobId,
}

impl W {
    fn new() -> W {
        let jobs = Jobs::new();
        let job = jobs.create(JobId::ROOT, Limits::UNLIMITED).unwrap();
        W {
            mm: Mm {
                db: FrameDb::new(4000, 60_000),
                mem: FakeMem::default(),
            },
            vmos: Vmos::new(),
            jobs,
            job,
        }
    }
    fn root(&mut self) -> VmoRef {
        self.vmos.reserve_one().unwrap();
        self.vmos
            .create_in(&mut self.jobs, PAGES, self.job, self.vmos.host_uids(1))
            .unwrap()
    }
    fn child(&mut self, src: VmoRef, mode: ChildMode) -> VmoRef {
        self.child_pages(src, mode, PAGES)
    }
    fn child_pages(&mut self, src: VmoRef, mode: ChildMode, pages: u64) -> VmoRef {
        self.vmos.reserve_n(2).unwrap();
        let c = self
            .vmos
            .child_prepare(
                &mut self.jobs,
                src.id,
                0,
                pages,
                self.job,
                mode,
                self.vmos.host_uids(2),
            )
            .unwrap();
        self.vmos
            .child_attach(&mut self.jobs, c.id, src.id, 0, pages, mode);
        c
    }
    fn write(&mut self, v: VmoRef, page: u64, byte: u8) {
        self.vmos
            .write(&mut self.mm, &mut self.jobs, v.id, page * PAGE, &[byte])
            .unwrap();
    }
    fn byte(&mut self, v: VmoRef, page: u64) -> u8 {
        self.bytes(v, page)[0]
    }
    /// The first 8 bytes of the page (a partial write leaves the rest of what was copied).
    fn bytes(&mut self, v: VmoRef, page: u64) -> [u8; 8] {
        let mut b = [0u8; 8];
        self.vmos
            .read(&mut self.mm, v.id, page * PAGE, &mut b)
            .unwrap();
        b
    }
    /// What every node of `nodes` shows at every page (frame numbers aside) and its bytes, the free frames and the live nodes.
    fn signature(&mut self, nodes: &[VmoRef]) -> Vec<String> {
        let mut out = Vec::new();
        for n in nodes {
            for page in 0..PAGES {
                let shows = match self.vmos.shows(n.id, page) {
                    Shows::Frame(_, own) => format!("frame own={own}"),
                    other => format!("{other:?}"),
                };
                let byte = if matches!(self.vmos.shows(n.id, page), Shows::Gone) {
                    [0; 8]
                } else {
                    self.bytes(*n, page)
                };
                out.push(format!("{} p{page}: {shows} bytes {byte:?}", n.id));
            }
        }
        out.push(format!(
            "free {} nodes {}",
            self.mm.db.free_count(),
            self.vmos.count()
        ));
        out
    }
}

/// What the call under test is.
#[derive(Clone, Copy, Debug)]
enum Op {
    /// `vmo_write` of every page of the VMO.
    Write,
    /// `vmo_commit` of every page of the VMO.
    Commit,
    /// `vmo_write` of three bytes in the middle of page 1 (the rest of the page is what was copied).
    Partial,
}

/// The call in slices: `stop` slices, then `mover`, then the rest. `Ok(sections)` or the refusal.
fn sliced(
    w: &mut W,
    op: Op,
    v: VmoRef,
    stop: u64,
    mover: &mut dyn FnMut(&mut W),
) -> Result<(u32, u8, bool), kcore::aspace::VmoError> {
    let data = vec![5u8; (PAGES * PAGE) as usize];
    let mut at = PlanAt::NEW;
    let (mut sections, mut moved) = (0u32, false);
    loop {
        sections += 1;
        assert!(sections < 4000, "a call that does not end");
        let done = match op {
            Op::Write => w
                .vmos
                .write_step(&mut w.mm, &mut w.jobs, v.id, 0, &data, &mut at)?,
            Op::Partial => {
                w.vmos
                    .write_step(&mut w.mm, &mut w.jobs, v.id, PAGE + 2, &data[..3], &mut at)?
            }
            Op::Commit => {
                w.vmos
                    .commit_step(&mut w.mm, &mut w.jobs, v.id, (0, PAGES), false, &mut at)?
            }
        };
        if done {
            return Ok((sections, at.restarts(), moved));
        }
        if u64::from(sections) == stop && !moved {
            moved = true;
            mover(w);
        }
    }
}

/// The call in one hold, on the same family with the mover already done.
fn whole(w: &mut W, op: Op, v: VmoRef) -> Result<(), kcore::aspace::VmoError> {
    let data = vec![5u8; (PAGES * PAGE) as usize];
    match op {
        Op::Write => w.vmos.write(&mut w.mm, &mut w.jobs, v.id, 0, &data),
        Op::Partial => w
            .vmos
            .write(&mut w.mm, &mut w.jobs, v.id, PAGE + 2, &data[..3]),
        Op::Commit => w.vmos.commit(&mut w.mm, &mut w.jobs, v.id, 0, PAGES),
    }
}

/// A private chain: the root (every page written) and `N` children, each of the one before.
fn chain() -> (W, Vec<VmoRef>) {
    let mut w = W::new();
    let root = w.root();
    for p in 0..PAGES {
        w.write(root, p, 7 + p as u8);
    }
    let mut nodes = vec![root];
    for _ in 0..N {
        let c = w.child(*nodes.last().unwrap(), ChildMode::Private);
        nodes.push(c);
    }
    (w, nodes)
}

/// The slice boundaries' neighbourhoods: links from the bottom at which a mover acts.
fn depths(stop: u64) -> Vec<usize> {
    let cursor = (kcore::mapwalk::WALK_BUDGET * stop) as usize;
    let mut v = vec![0, 1, 63, cursor - 1, cursor, cursor + 1, N - 1];
    v.retain(|&d| d < N);
    v.sort_unstable();
    v.dedup();
    v
}

/// Run `op` at the bottom of a fresh chain, sliced with `mover` after slice `stop`, and again unsliced with the mover first: the two families must be the same.
fn check_chain(
    op: Op,
    stop: u64,
    mover: &dyn Fn(&mut W, &[VmoRef]),
    mover_name: &str,
    depth: usize,
) -> Result<(), kcore::aspace::VmoError> {
    let (mut w, nodes) = chain();
    let bottom = *nodes.last().unwrap();
    let ns = nodes.clone();
    let before = w.vmos.count();
    let got = sliced(&mut w, op, bottom, stop, &mut |w| mover(w, &ns));
    // (a call that ended before the slice the mover waits for was not moved under: nothing to compare)
    if matches!(got, Ok((_, _, false))) {
        return Ok(());
    }
    let (mut c, cn) = chain();
    mover(&mut c, &cn);
    let want = whole(&mut c, op, *cn.last().unwrap());
    assert_eq!(
        got.map(|_| ()),
        want,
        "{op:?} {mover_name} stop {stop} depth {depth}"
    );
    let _ = before;
    assert_eq!(
        w.signature(&nodes),
        c.signature(&cn),
        "{op:?} {mover_name} stop {stop} depth {depth}"
    );
    assert_eq!(w.vmos.audit_families(true), Ok(()), "{mover_name}");
    w.mm.db.audit().unwrap();
    want
}

#[test]
fn a_write_or_commit_planned_in_slices_is_what_the_unsliced_call_does_after_a_cow_insert() {
    for op in [Op::Write, Op::Commit, Op::Partial] {
        for stop in STOPS {
            for d in depths(stop) {
                for q in [0u64, 1, 2] {
                    let _ = check_chain(
                        op,
                        stop,
                        &move |w, nodes| w.write(nodes[N - d], q, 9),
                        "cow insert",
                        d,
                    );
                }
            }
        }
    }
}

#[test]
fn a_write_or_commit_planned_in_slices_is_what_the_unsliced_call_does_after_a_decommit() {
    for op in [Op::Write, Op::Commit, Op::Partial] {
        for stop in STOPS {
            for d in depths(stop) {
                for q in [0u64, 1, 2] {
                    let _ = check_chain(
                        op,
                        stop,
                        &move |w, nodes| {
                            w.vmos
                                .decommit(&mut w.mm, &mut w.jobs, nodes[N - d].id, q, 1)
                                .unwrap();
                        },
                        "decommit",
                        d,
                    );
                }
            }
        }
    }
}

#[test]
fn a_write_or_commit_planned_in_slices_is_what_the_unsliced_call_does_after_a_snapshot() {
    for op in [Op::Write, Op::Commit, Op::Partial] {
        for stop in STOPS {
            for d in depths(stop) {
                let _ = check_chain(
                    op,
                    stop,
                    &move |w, nodes| {
                        w.write(nodes[N - d], 0, 3);
                        let _ = w.child(nodes[N - d], ChildMode::Snapshot);
                    },
                    "snapshot",
                    d,
                );
            }
        }
    }
}

/// A chain of hidden nodes (each step writes the current node and takes a SNAPSHOT of it): closing `leaves[i]` folds its hidden node away.
fn hidden_chain() -> (W, Vec<VmoRef>, VmoRef) {
    let mut w = W::new();
    let root = w.root();
    w.write(root, 0, 7);
    let mut leaves = Vec::new();
    let mut cur = root;
    for i in 0..N {
        w.write(cur, 1, i as u8);
        let next = w.child(cur, ChildMode::Snapshot);
        leaves.push(cur);
        cur = next;
    }
    (w, leaves, cur)
}

#[test]
fn a_write_or_commit_planned_in_slices_is_what_the_unsliced_call_does_after_a_merge() {
    for op in [Op::Write, Op::Commit] {
        for stop in FEW {
            for d in depths(stop) {
                if d == 0 || d >= N - 1 {
                    continue;
                }
                let (mut w, leaves, bottom) = hidden_chain();
                let leaf = leaves[N - d];
                let before = w.vmos.count();
                let got = sliced(&mut w, op, bottom, stop, &mut |w| {
                    w.vmos.release(&mut w.mm, &mut w.jobs, leaf.id).unwrap();
                });
                assert!(
                    w.vmos.count() < before,
                    "{op:?} stop {stop} depth {d}: folded"
                );
                let (mut c, cl, cb) = hidden_chain();
                c.vmos
                    .release(&mut c.mm, &mut c.jobs, cl[N - d].id)
                    .unwrap();
                let want = whole(&mut c, op, cb);
                assert_eq!(got.map(|_| ()), want, "{op:?} stop {stop} depth {d}");
                let mut all = leaves.clone();
                all.push(bottom);
                let mut call = cl.clone();
                call.push(cb);
                all.retain(|n| w.vmos.shows(n.id, 0) != Shows::Gone);
                call.retain(|n| c.vmos.shows(n.id, 0) != Shows::Gone);
                assert_eq!(
                    w.signature(&all),
                    c.signature(&call),
                    "{op:?} stop {stop} depth {d}"
                );
                assert_eq!(w.vmos.audit_families(true), Ok(()));
            }
        }
    }
}

/// A hidden node `H` with the page 0 frame, a node `R` under it about to write it, and 300 other children, each with a page 0 of its own (so that the takeover is allowed when
/// nobody else reads it).
struct Scan {
    w: W,
    r: VmoRef,
    hidden: u64,
    others: Vec<VmoRef>,
}

fn scan_family() -> Scan {
    let mut w = W::new();
    let r = w.root();
    w.write(r, 0, 7);
    w.write(r, 1, 8);
    let mut others = vec![w.child(r, ChildMode::Snapshot)];
    for _ in 1..N {
        let c = w.child(r, ChildMode::Snapshot);
        others.push(c);
    }
    for &c in &others {
        w.write(c, 0, 1);
    }
    let hidden = w.vmos.parent_of(r.id).unwrap();
    Scan {
        w,
        r,
        hidden,
        others,
    }
}

/// The write of page 0 of `R`, sliced, with `mover` after slice `stop`; and the control. Both end as the same status and the same family (the takeover or the copy).
fn check_scan(stop: u64, mover: &dyn Fn(&mut Scan), name: &str) {
    let mut s = scan_family();
    let mut at = PlanAt::NEW;
    let (mut sections, mut moved) = (0u32, false);
    let got = loop {
        sections += 1;
        assert!(sections < 100, "{name}: a write that does not end");
        let r =
            s.w.vmos
                .write_step(&mut s.w.mm, &mut s.w.jobs, s.r.id, 0, &[9], &mut at);
        match r {
            Ok(true) => break Ok(()),
            Ok(false) => {
                if u64::from(sections) == stop && !moved {
                    moved = true;
                    mover(&mut s);
                }
            }
            Err(e) => break Err(e),
        }
    };
    let mut c = scan_family();
    mover(&mut c);
    let want = c.w.vmos.write(&mut c.w.mm, &mut c.w.jobs, c.r.id, 0, &[9]);
    assert_eq!(got, want, "{name} stop {stop}");
    if got.is_ok() || got == Err(kcore::aspace::VmoError::Busy) {
        let mut all = s.others.clone();
        all.push(s.r);
        let mut call = c.others.clone();
        call.push(c.r);
        assert_eq!(
            s.w.signature(&all),
            c.w.signature(&call),
            "{name} stop {stop}"
        );
        // (every other reader still sees the old byte or its own: nothing was taken over under a reader)
        if got.is_ok() {
            assert_eq!(s.w.byte(s.r, 0), 9);
        }
    }
    assert_eq!(s.w.vmos.audit_families(true), Ok(()), "{name}");
    s.w.mm.db.audit().unwrap();
    let _ = s.hidden;
}

#[test]
fn a_takeover_planned_in_slices_is_not_applied_over_a_new_reader() {
    for stop in FEW {
        check_scan(
            stop,
            &|s| {
                let c = s.w.child(s.r, ChildMode::Snapshot);
                s.others.push(c);
            },
            "new reader",
        );
    }
}

#[test]
fn a_takeover_planned_in_slices_sees_a_swap_out_or_a_decommit_of_the_frame() {
    for stop in FEW {
        check_scan(
            stop,
            &|s| {
                let hidden = s.hidden;
                let pfn =
                    s.w.vmos
                        .swap_out_page(hidden, 0, 5, &|f| s.w.mm.db.is_pinned(f))
                        .expect("the frame of the hidden node goes out");
                s.w.mm.db.dec(pfn).unwrap();
            },
            "swap-out",
        );
        check_scan(
            stop,
            &|s| {
                let hidden = s.hidden;
                s.w.vmos
                    .decommit(&mut s.w.mm, &mut s.w.jobs, hidden, 0, 1)
                    .unwrap();
            },
            "decommit",
        );
    }
}

/// A family that changes after **every** slice: the plan begins again twice and then is one hold with its apply (OD418's backstop); a step cap makes a plan that never would fail.
#[test]
fn a_family_that_keeps_changing_ends_the_plan_in_one_hold_after_two_restarts() {
    for op in [Op::Write, Op::Commit] {
        let (mut w, nodes) = chain();
        let bottom = *nodes.last().unwrap();
        let data = vec![5u8; (PAGES * PAGE) as usize];
        let mut at = PlanAt::NEW;
        let mut sections = 0u32;
        loop {
            sections += 1;
            assert!(
                sections <= 3 * (N as u32 / 128 + 2) * PAGES as u32,
                "{op:?}: {sections} sections: the plan keeps restarting"
            );
            let done = match op {
                Op::Write | Op::Partial => w
                    .vmos
                    .write_step(&mut w.mm, &mut w.jobs, bottom.id, 0, &data, &mut at)
                    .unwrap(),
                Op::Commit => w
                    .vmos
                    .commit_step(
                        &mut w.mm,
                        &mut w.jobs,
                        bottom.id,
                        (0, PAGES),
                        false,
                        &mut at,
                    )
                    .unwrap(),
            };
            if done {
                break;
            }
            // (every slice ends with a change: a node made)
            let _ = w.child(bottom, ChildMode::Private);
        }
        assert_eq!(at.restarts(), 2, "{op:?}");
        assert_eq!(
            w.byte(bottom, 0),
            if matches!(op, Op::Write) { 5 } else { 7 }
        );
        assert_eq!(w.vmos.audit_families(true), Ok(()));
        w.mm.db.audit().unwrap();
    }
}

/// A RESERVE VMO under 300 hidden nodes (a stack that was forked 300 times): pages 2 and 3 are nobody's, so a commit of them is charged to the job **once, at the apply**,
/// however many times its plan began again: once (a change after the first page was planned: the plan is made again), or twice and then held (a family that changes after every
/// slice). The ledger and the family end as the unsliced commit leaves them.
#[test]
fn a_reserve_commit_is_charged_at_the_apply_once_whatever_the_plan_restarts() {
    let build = || {
        let mut w = W::new();
        w.vmos.reserve_one().unwrap();
        let r = w
            .vmos
            .create_with(&mut w.jobs, PAGES, w.job, true, w.vmos.host_uids(1))
            .unwrap();
        w.vmos.commit(&mut w.mm, &mut w.jobs, r.id, 1, 1).unwrap();
        for i in 0..N {
            w.write(r, 1, i as u8);
            let _ = w.child(r, ChildMode::Snapshot);
        }
        (w, r)
    };
    let pages = |w: &W| w.jobs.usage(w.job).unwrap().pages;
    // the control: one hold
    let (mut c, cr) = build();
    let before = pages(&c);
    c.vmos.commit(&mut c.mm, &mut c.jobs, cr.id, 2, 2).unwrap();
    let want = pages(&c) - before;
    assert!(
        want >= 2,
        "pages 2 and 3 were nobody's: they are charged ({want})"
    );
    // the sliced call: a change after slice 4 (page 2 planned, page 3's climb begun), or after every slice
    for (every, restarts) in [(false, 1u8), (true, 2)] {
        let (mut w, r) = build();
        let before = pages(&w);
        let mut at = PlanAt::NEW;
        let (mut sections, mut movers) = (0u32, 0u64);
        loop {
            sections += 1;
            assert!(sections < 200, "a commit that does not end");
            if w.vmos
                .commit_step(&mut w.mm, &mut w.jobs, r.id, (2, 2), false, &mut at)
                .unwrap()
            {
                break;
            }
            if every || sections == 4 {
                // (a SNAPSHOT is charged its own pages: what the movers cost is not the commit's)
                let b = pages(&w);
                let _ = w.child(r, ChildMode::Snapshot);
                movers += pages(&w) - b;
            }
        }
        assert_eq!(at.restarts(), restarts, "every: {every}");
        assert_eq!(
            pages(&w) - before - movers,
            want,
            "every: {every}: charged once, at the apply"
        );
        assert_eq!(w.vmos.audit_families(true), Ok(()));
    }
}

/// A RESERVE VMO under 300 hidden nodes, its first 64 pages committed (a stack forked 300 times), set up to be decommitted (pages 0 to 64) or shrunk to nothing: its job's
/// pages after the call, from the plan made a slice at a time with `mover` after slice `stop`, against the unsliced step with the mover first.
/// The pages of the VMO the range tests cut (a stack: 1024 pages, 64 of them committed).
const BIG: u64 = 1024;

fn range_after(shrink: bool, stop: u64, sliced: bool, mover: &dyn Fn(&mut W, VmoRef)) -> u64 {
    let mut w = W::new();
    w.vmos.reserve_one().unwrap();
    let r = w
        .vmos
        .create_with(&mut w.jobs, BIG, w.job, true, w.vmos.host_uids(1))
        .unwrap();
    w.vmos.commit(&mut w.mm, &mut w.jobs, r.id, 0, 64).unwrap();
    w.vmos.set_resizable(r.id);
    for i in 0..N {
        w.write(r, 0, i as u8);
        let _ = w.child_pages(r, ChildMode::Snapshot, BIG);
    }
    let (first, end, to) = if shrink {
        (0, BIG, Some(0))
    } else {
        (0, BIG, None)
    };
    assert!(w
        .vmos
        .range_begin(&mut w.jobs, r.id, first, end, to)
        .unwrap());
    let mut frames = [0u64; kcore::aspace::RANGE_STEP];
    if !sliced || stop == 0 {
        mover(&mut w, r);
    }
    let mut plan = kcore::aspace::StepPlan::EMPTY;
    let (mut sections, mut moved) = (0u64, !sliced || stop == 0);
    loop {
        sections += 1;
        assert!(sections < 20_000, "a step that does not end");
        if !sliced {
            let st = w
                .vmos
                .range_step(&mut w.jobs, r.id, &mut frames, &|_, _| false)
                .unwrap();
            w.vmos.range_free(&mut w.mm, &frames[..st.n]);
            if st.done {
                break;
            }
            continue;
        }
        if !w.vmos.range_plan(r.id, frames.len(), &mut plan).unwrap() {
            if sections == stop && !moved {
                moved = true;
                mover(&mut w, r);
            }
            continue;
        }
        let st = w
            .vmos
            .range_step_planned(&mut w.jobs, r.id, &mut frames, &|_, _| false, Some(&plan))
            .unwrap();
        plan.clear();
        w.vmos.range_free(&mut w.mm, &frames[..st.n]);
        if st.done {
            break;
        }
    }
    // (a plan that is made in slices is moved under, when it has slices: a shrink's)
    assert!(
        moved || !shrink,
        "the mover never ran (stop {stop}, sections {sections}, shrink {shrink})"
    );
    w.vmos.range_end(&mut w.mm, &mut w.jobs, r.id, true);
    assert_eq!(w.vmos.audit_families(true), Ok(()));
    w.jobs.usage(w.job).unwrap().pages
}

#[test]
fn a_decommit_or_shrink_step_planned_in_slices_is_credited_as_the_unsliced_step_is() {
    // (the movers: the topmost hidden ancestor gives up its pages 1 to 63, which the VMO's window showed and which only it holds; a SNAPSHOT of the VMO, a node made in the family)
    type Mover = Box<dyn Fn(&mut W, VmoRef)>;
    let movers: Vec<(&str, Mover)> = vec![
        (
            "ancestor decommit",
            Box::new(|w, r| {
                let mut h = w.vmos.parent_of(r.id).unwrap();
                while let Some(up) = w.vmos.parent_of(h) {
                    h = up;
                }
                w.vmos.decommit(&mut w.mm, &mut w.jobs, h, 1, 63).unwrap();
            }),
        ),
        ("nothing", Box::new(|_, _| {})),
    ];
    for shrink in [false, true] {
        for stop in if shrink { vec![0u64, 1, 2, 3] } else { vec![0] } {
            for (name, mover) in &movers {
                let got = range_after(shrink, stop, true, mover.as_ref());
                let want = range_after(shrink, stop, false, mover.as_ref());
                assert_eq!(got, want, "shrink {shrink} stop {stop} mover {name}");
            }
        }
    }
}

/// A copy logged between two slices (another thread's COW copy of a page of the hidden node): `copies_pending`, which the shape does not count, makes a planned takeover a
/// copy at the apply (COW1); the family ends as the unsliced write leaves it, with a frame more taken.
#[test]
fn a_takeover_planned_in_slices_becomes_a_copy_when_a_copy_is_logged_meanwhile() {
    for stop in FEW {
        check_scan(
            stop,
            &|s| {
                s.w.vmos.set_logger(5);
                let c = s.others[0];
                s.w.write(c, 1, 9);
            },
            "logged copy",
        );
    }
}

/// A SNAPSHOT fence raised on the VMO between two slices: the write is refused as the unsliced one is (`Busy`), and nothing changed.
#[test]
fn a_write_planned_in_slices_is_refused_by_a_fence_raised_meanwhile() {
    for stop in FEW {
        check_scan(
            stop,
            &|s| {
                let (r, c) = (s.r, s.others[0]);
                s.w.vmos.snapshot_fence(r.id, c.id);
            },
            "fence",
        );
    }
}

/// A SNAPSHOT fence raised on the VMO at the bottom of a chain between two slices: a write and a commit are refused as the unsliced ones are (`Busy`), nothing changed
/// (the fence check of the apply: `plan_make`, `commit_page`).
#[test]
fn a_write_or_commit_planned_in_slices_on_a_chain_is_refused_by_a_fence_raised_meanwhile() {
    for op in [Op::Write, Op::Commit, Op::Partial] {
        for stop in [1u64, 2] {
            let r = check_chain(
                op,
                stop,
                &|w, nodes| {
                    w.vmos.snapshot_fence(nodes[N].id, nodes[N - 1].id);
                },
                "fence",
                0,
            );
            assert_eq!(r, Err(kcore::aspace::VmoError::Busy), "{op:?} stop {stop}");
        }
    }
}
