//! T324 (PG1, PIN1, PIN4, COW1, J6): swap, against a reference. A VMO of pages is written, pages are written out through a fake swap backend (a map from slot
//! to bytes, which the harness fills from the area's window as a real swap pager does), answered in any order, some of them failing, and read back on
//! touch; every page must read what the reference says it holds, whatever became of it. Also: the slots in use are the pages out and the writes in
//! flight (J6's swap identity) after every step; a page is never lost when a write fails or is overtaken by a store; a hidden node's page can be out
//! and a child that inherits it reads it back; the commit limit counts the slots of a live area and not those of a dead one.
//!
//! The negative control (`freeing_the_frame_before_the_ack_loses_the_page`) does what a kernel that freed a page's frame when the write was **queued**
//! would do, and has the backend's write fail: the page must then read wrong, and the model must say so.
//!
//! Every loop here is bounded by a constant or by the pages it makes (a fake backend that could loop has a cap).
mod common;
use common::{FakeMem, Rng};
use kcore::aspace::{ChildMode, VmoError, Vmos};
use kcore::frame::FrameDb;
use kcore::job::{JobId, Jobs, Limits};
use kcore::pagetable::PhysMem;
use kcore::swap::{Area, Fetch, Outcome, Read, Stage, ROOM_VMO};
use kcore::vmofam::Single;
use kcore::Mm;
use std::collections::HashMap;

const PAGE: u64 = 4096;
const AREA: u64 = 1;
const WINDOW: u64 = 4;
const SLOTS: u64 = 64;

struct W {
    mm: Mm<FakeMem>,
    vmos: Vmos,
    jobs: Jobs,
    /// The area (`None` once it died: its pager's body let it go).
    swap: Option<Area>,
    /// The fake swap device: local slot number to the bytes written there.
    disk: HashMap<u64, Vec<u8>>,
    /// Writes queued and not answered: (window index, local slot, vmo, page).
    pending: Vec<(usize, u64, u64, u64)>,
    job: JobId,
}

fn world() -> W {
    let mut mm = Mm {
        db: FrameDb::new(4000, 2000),
        mem: FakeMem::default(),
    };
    let jobs = Jobs::new();
    let job = jobs.create(JobId::ROOT, Limits::UNLIMITED).unwrap();
    let mut frames = Vec::new();
    for _ in 0..WINDOW {
        let f = mm.db.alloc().unwrap();
        mm.db.pin(f).unwrap();
        frames.push(f);
    }
    let swap = Some(Area::new(AREA, kcore::aspace::VmoRef { id: 0, uid: 0 }, frames).unwrap());
    assert_eq!(
        jobs.swap_attach(AREA, SLOTS, None),
        kcore::job::SwapAttach::Ok
    );
    W {
        mm,
        vmos: Vmos::new(),
        jobs,
        swap,
        disk: HashMap::new(),
        pending: Vec::new(),
        job,
    }
}

fn bytes_of(mm: &Mm<FakeMem>, pfn: u64) -> Vec<u8> {
    let mut out = Vec::with_capacity(PAGE as usize);
    for w in 0..PAGE / 8 {
        out.extend_from_slice(&mm.mem.read_u64((pfn << 12) + w * 8).to_le_bytes());
    }
    out
}

fn put_bytes(mm: &mut Mm<FakeMem>, pfn: u64, b: &[u8]) {
    for (w, c) in b.chunks(8).enumerate() {
        let mut a = [0u8; 8];
        a.copy_from_slice(c);
        mm.mem
            .write_u64((pfn << 12) + w as u64 * 8, u64::from_le_bytes(a));
    }
}

impl W {
    /// A plain VMO of `pages` committed pages, page `p` filled with byte `seed + p`.
    fn vmo(&mut self, pages: u64, seed: u8) -> u64 {
        let id = self
            .vmos
            .create_with(
                &mut self.jobs,
                pages,
                self.job,
                true,
                self.vmos.host_uids(1),
            )
            .unwrap();
        self.vmos
            .commit(&mut self.mm, &mut self.jobs, id.id, 0, pages)
            .unwrap();
        for p in 0..pages {
            self.write(id.id, p, seed.wrapping_add(p as u8));
        }
        id.id
    }

    fn write(&mut self, id: u64, page: u64, v: u8) {
        for _ in 0..4 {
            match self
                .vmos
                .write(&mut self.mm, &mut self.jobs, id, page * PAGE, &[v; 64])
            {
                Ok(()) => return,
                Err(VmoError::NeedPager) => self.bring_back(),
                Err(e) => panic!("write: {e:?}"),
            }
        }
        panic!("a write needed the pager four times running");
    }

    /// Decommit page `page` of `id` (as `vmo_decommit` does: the page is taken, a page out on swap goes with its slot, a write-out under way is over) and
    /// commit it again, so that it reads as zeros.
    fn decommit(&mut self, id: u64, page: u64) {
        assert_eq!(
            self.vmos
                .range_begin(&mut self.jobs, id, page, page + 1, None),
            Ok(true)
        );
        let mm = &self.mm;
        let mut batch = [0u64; kcore::aspace::RANGE_STEP];
        let st = self
            .vmos
            .range_step(&mut self.jobs, id, &mut batch, &|p, own| {
                mm.db.pins(p).is_some_and(|n| n > own)
            })
            .unwrap();
        self.vmos.range_free(&mut self.mm, &batch[..st.n]);
        assert!(st.done && st.err.is_none());
        assert!(
            !self.vmos.range_end(&mut self.mm, &mut self.jobs, id, true),
            "a decommit takes a page whose write-out is under way"
        );
        self.vmos
            .commit(&mut self.mm, &mut self.jobs, id, page, 1)
            .unwrap();
    }

    /// The first byte of the page, reading it back from the device if it is out.
    fn read(&mut self, id: u64, page: u64) -> u8 {
        for _ in 0..4 {
            let mut b = [0u8; 1];
            match self.vmos.read(&mut self.mm, id, page * PAGE, &mut b) {
                Ok(()) => return b[0],
                Err(VmoError::NeedPager) => self.bring_back(),
                Err(e) => panic!("read: {e:?}"),
            }
        }
        panic!("a read needed the pager four times running");
    }

    /// The need the last access posted: read the page back through the area (begin, the backend's read, done).
    fn bring_back(&mut self) {
        let need = self.vmos.take_need().expect("a need was posted");
        assert_eq!(u64::from(need.pager), AREA, "the area the slot names");
        // (a full window: the pager answers a write first, which frees a window page; bounded by the window)
        for _ in 0..=WINDOW {
            let mut one = Single::new(&mut self.mm, &mut self.vmos, &mut self.jobs);
            if kcore::swap::in_begin(&mut one, self.swap.as_mut().unwrap(), need) != Fetch::NoWindow
            {
                break;
            }
            self.answer(0, true);
        }
        // (the read that began above, found again: it is the one on the table)
        let mut one = Single::new(&mut self.mm, &mut self.vmos, &mut self.jobs);
        let f = match self.swap.as_ref().unwrap().find_read(need.vmo, need.page) {
            Some(i) => Fetch::Started(i),
            None => kcore::swap::in_begin(&mut one, self.swap.as_mut().unwrap(), need),
        };
        let idx = match f {
            Fetch::Started(i) => i,
            Fetch::Joined | Fetch::Gone => return,
            other => panic!("in_begin: {other:?}"),
        };
        let io = self.swap.as_ref().unwrap().io(idx).unwrap();
        let local = io.slot & ((1 << kcore::job::SWAP_AREA_SHIFT) - 1);
        let wp = self.swap.as_ref().unwrap().window_pfn(idx).unwrap();
        let data = self
            .disk
            .get(&local)
            .cloned()
            .unwrap_or_else(|| vec![0u8; PAGE as usize]);
        put_bytes(&mut self.mm, wp, &data);
        self.swap.as_mut().unwrap().mark_sent(idx);
        let mut one = Single::new(&mut self.mm, &mut self.vmos, &mut self.jobs);
        match kcore::swap::in_done(&mut one, self.swap.as_mut().unwrap(), idx, true) {
            Read::Brought { vmo, page } => {
                assert_eq!((vmo, page), (need.vmo, need.page));
            }
            other => panic!("in_done: {other:?}"),
        }
    }

    /// Begin and stage the write-out of a page (there are no mappings in the host world, so the take-away is empty); the backend's write happens now and
    /// the answer is the caller's to give. `None` when the page is not one to take.
    fn out(&mut self, id: u64, page: u64) -> Option<usize> {
        let vr_8198 = self.vmos.vr(id);
        let mut one = Single::new(&mut self.mm, &mut self.vmos, &mut self.jobs);
        let pfn = kcore::swap::out_begin(&mut one, vr_8198, page)?;
        let vr_8709 = vr_8198;
        match kcore::swap::out_stage(&mut one, self.swap.as_mut().unwrap(), vr_8709, page, pfn) {
            Stage::Staged { idx, local } => {
                let wp = self.swap.as_ref().unwrap().window_pfn(idx).unwrap();
                self.swap.as_mut().unwrap().mark_sent(idx);
                self.pending.push((idx, local, id, page));
                // (the pager writes the window page to its device when it gets the request: the harness does it at the answer, below)
                let _ = wp;
                Some(idx)
            }
            Stage::GivenUp | Stage::Full => None,
        }
    }

    /// The pager answers the `n`th pending write: it writes the window page to the slot (`ok`) or fails.
    fn answer(&mut self, n: usize, ok: bool) -> Outcome {
        let (idx, local, _, _) = self.pending.remove(n);
        if ok {
            let wp = self.swap.as_ref().unwrap().window_pfn(idx).unwrap();
            let b = bytes_of(&self.mm, wp);
            self.disk.insert(local, b);
        }
        let mut one = Single::new(&mut self.mm, &mut self.vmos, &mut self.jobs);
        kcore::swap::out_done(&mut one, self.swap.as_mut().unwrap(), idx, ok)
    }

    /// J6's swap identity and the pins' sum, after a step.
    fn audit(&self) {
        assert_eq!(
            self.jobs.swap_used(),
            self.vmos.swapped_pages() + self.swap.as_ref().map_or(0, |a| a.writes() as u64),
            "slots in use are the pages out and the writes in flight"
        );
        self.jobs.swap_audit().unwrap();
        assert_eq!(
            self.swap.as_ref().map_or(0, |a| a.writes() as u64) as usize,
            self.pending.len()
        );
    }
}

#[test]
fn a_page_written_out_reads_back_what_it_held() {
    let mut w = world();
    let id = w.vmo(8, 10);
    let frames = w.vmos.frames_held();
    assert!(w.out(id, 3).is_some());
    // in transit: the frame is still the page's, and the slot is taken
    assert_eq!(
        w.vmos.frames_held(),
        frames,
        "the frame stays until the ack"
    );
    assert_eq!(w.jobs.swap_used(), 1);
    assert_eq!(w.answer(0, true), Outcome::Swapped);
    assert_eq!(
        w.vmos.frames_held(),
        frames - 1,
        "the frame went with the ack"
    );
    assert_eq!(w.vmos.swapped_pages(), 1);
    w.audit();
    assert_eq!(w.read(id, 3), 13, "the page came back from the device");
    assert_eq!(w.jobs.swap_used(), 0, "and the slot went back");
    assert_eq!(w.vmos.frames_held(), frames);
    w.audit();
}

#[test]
fn a_failed_write_keeps_the_page_and_a_store_in_transit_wins() {
    let mut w = world();
    let id = w.vmo(8, 20);
    // the device fails the write
    assert!(w.out(id, 1).is_some());
    assert_eq!(w.answer(0, false), Outcome::Kept);
    assert_eq!(w.vmos.swapped_pages(), 0);
    assert_eq!(w.jobs.swap_used(), 0, "the slot went back");
    assert_eq!(w.read(id, 1), 21, "the page is where it was");
    // a store while the write is in flight: the page is dirty again, the written copy is stale and is never used
    assert!(w.out(id, 2).is_some());
    w.write(id, 2, 99);
    assert_eq!(
        w.answer(0, true),
        Outcome::Kept,
        "the store cancelled the write-out"
    );
    assert_eq!(w.read(id, 2), 99);
    assert_eq!(w.vmos.swapped_pages(), 0);
    // a read of the page in flight (a touch) cancels the transit too: a mapping may come of it
    assert!(w.out(id, 4).is_some());
    assert_eq!(
        w.read(id, 4),
        24,
        "a copy through the kernel reads the frame still there"
    );
    w.vmos.touch(id, 4);
    assert_eq!(w.answer(0, true), Outcome::Kept);
    w.audit();
}

#[test]
fn a_page_is_taken_once_and_a_pinned_one_not_at_all() {
    let mut w = world();
    let id = w.vmo(4, 1);
    assert!(w.out(id, 0).is_some());
    assert!(w.out(id, 0).is_none(), "in transit already");
    let pfn = w.vmos.own_frame(id, 1).unwrap();
    w.mm.db.pin(pfn).unwrap();
    assert!(
        w.out(id, 1).is_none(),
        "a pinned frame is never written out"
    );
    w.mm.db.unpin(pfn).unwrap();
    assert!(w.out(id, 1).is_some());
    assert_eq!(w.answer(0, true), Outcome::Swapped);
    assert_eq!(w.answer(0, true), Outcome::Swapped);
    // a second answer to the same window page is a stray
    let mut one = Single::new(&mut w.mm, &mut w.vmos, &mut w.jobs);
    assert_eq!(
        kcore::swap::out_done(&mut one, w.swap.as_mut().unwrap(), 0, true),
        Outcome::Stray
    );
    w.audit();
}

#[test]
fn the_window_bounds_the_writes_in_flight() {
    let mut w = world();
    let id = w.vmo(16, 5);
    for p in 0..WINDOW {
        assert!(w.out(id, p).is_some(), "page {p}");
    }
    assert!(w.out(id, WINDOW).is_none(), "no window page is free");
    assert_eq!(w.swap.as_ref().unwrap().writes() as u64, WINDOW);
    assert_eq!(w.answer(0, true), Outcome::Swapped);
    assert!(w.out(id, WINDOW).is_some(), "an answer freed one");
    for _ in 0..WINDOW {
        w.answer(0, true);
    }
    w.audit();
    for p in 0..16 {
        let want = 5u8.wrapping_add(p as u8);
        assert_eq!(w.read(id, p), want, "page {p}");
    }
}

#[test]
fn a_hidden_nodes_page_on_swap_is_read_back_for_the_child_that_inherits_it() {
    let mut w = world();
    let id = w.vmo(6, 30);
    w.vmos.reserve_n(2).unwrap();
    let child = w
        .vmos
        .child_prepare(
            &mut w.jobs,
            id,
            0,
            6,
            w.job,
            ChildMode::Snapshot,
            w.vmos.host_uids(2),
        )
        .unwrap();
    w.vmos
        .child_attach(&mut w.jobs, child.id, id, 0, 6, ChildMode::Snapshot);
    // the parent writes page 2 after the snapshot: the child keeps the old one in the hidden node
    w.write(id, 2, 77);
    // the pages the snapshot moved to the hidden node are the sweep's to find: the sweep ages them, then names them, in runs
    let mut out_total = 0u64;
    for _ in 0..40 {
        let Some(pick) = w.vmos.swap_scan(&mut |_| false) else {
            break;
        };
        if let Some((a, b)) = pick.run {
            for page in a..b {
                if w.pending.len() as u64 == WINDOW {
                    while !w.pending.is_empty() {
                        w.answer(0, true);
                    }
                }
                if w.out(pick.vmo.id, page).is_some() {
                    out_total += 1;
                }
            }
        }
    }
    while !w.pending.is_empty() {
        w.answer(0, true);
    }
    assert!(
        out_total >= 5,
        "the hidden node's pages were taken ({out_total})"
    );
    w.audit();
    assert_eq!(
        w.read(child.id, 2),
        32,
        "the child sees the page as it was at the snapshot"
    );
    assert_eq!(w.read(id, 2), 77, "the parent sees its own write");
    for p in [0u64, 1, 3, 4, 5] {
        assert_eq!(
            w.read(child.id, p),
            30u8.wrapping_add(p as u8),
            "child page {p}"
        );
        assert_eq!(w.read(id, p), 30u8.wrapping_add(p as u8), "parent page {p}");
    }
    w.audit();
}

#[test]
fn the_commit_limit_counts_the_slots_of_a_live_area_only() {
    let mut w = world();
    let base = w.jobs.commit_limit();
    assert_eq!(w.jobs.swap_slots(), SLOTS);
    // a second area, then its death: the limit falls by its slots, and what is committed stays
    let mut mm_frames = Vec::new();
    for _ in 0..2 {
        let f = w.mm.db.alloc().unwrap();
        w.mm.db.pin(f).unwrap();
        mm_frames.push(f);
    }
    let second = Area::new(2, kcore::aspace::VmoRef { id: 0, uid: 0 }, mm_frames).unwrap();
    assert_eq!(w.jobs.swap_attach(2, 10, None), kcore::job::SwapAttach::Ok);
    assert_eq!(w.jobs.commit_limit(), base.saturating_add(10));
    {
        let mut one = Single::new(&mut w.mm, &mut w.vmos, &mut w.jobs);
        // (the area is its pager's: taken out of the body once, so its death runs once)
        assert_eq!(kcore::swap::die(&mut one, second), 10);
    }
    assert_eq!(
        w.jobs.commit_limit(),
        base,
        "the dead area's slots are not counted"
    );
    // the first area is unaffected
    let id = w.vmo(2, 1);
    assert!(w.out(id, 0).is_some());
    assert_eq!(w.answer(0, true), Outcome::Swapped);
    w.audit();
}

#[test]
fn a_dead_area_undoes_its_writes_and_fails_its_pages() {
    let mut w = world();
    let id = w.vmo(6, 40);
    for p in 0..3 {
        assert!(w.out(id, p).is_some());
    }
    // two are answered, one is in flight when the pager dies
    assert_eq!(w.answer(0, true), Outcome::Swapped);
    assert_eq!(w.answer(0, true), Outcome::Swapped);
    {
        let mut one = Single::new(&mut w.mm, &mut w.vmos, &mut w.jobs);
        kcore::swap::die(&mut one, w.swap.take().unwrap());
    }
    w.pending.clear();
    // the page that was in flight kept its frame; the two that were out stay out, and the area is dead
    assert_eq!(w.vmos.swapped_pages(), 2);
    assert_eq!(
        w.jobs.swap_used(),
        2,
        "the slots of the pages still out stay in use"
    );
    assert_eq!(
        w.read(id, 2),
        42,
        "the page whose write was cut short kept its frame"
    );
    let mut b = [0u8];
    assert_eq!(
        w.vmos.read(&mut w.mm, id, 0, &mut b),
        Err(VmoError::NeedPager)
    );
    let need = w.vmos.take_need().unwrap();
    // (a read of a page on a dead area fails, a PAGER exception in the kernel: the area is gone from its pager's body, and its slot still names it)
    assert!(w.swap.is_none());
    assert!(w.vmos.swap_still_needed(need).is_some());
    // the pages that never went out read as ever
    for p in 2..6 {
        assert_eq!(w.read(id, p), 40u8.wrapping_add(p as u8));
    }
    // freeing the VMO gives the slots back
    w.vmos.release(&mut w.mm, &mut w.jobs, id).unwrap();
    assert_eq!(w.jobs.swap_used(), 0);
}

/// The room wait's key is a VMO id no family can have (a tag is below 2^32 in the high half).
#[test]
fn the_room_waits_key_is_no_vmos() {
    assert_eq!(ROOM_VMO.id, u64::MAX);
    assert_eq!(
        ROOM_VMO.id >> 32,
        0xffff_ffff,
        "a family's tag is never this"
    );
    // (no VMO has this uid: the counter refuses past `UID_LIMIT`)
    const _: () = assert!(ROOM_VMO.uid > kcore::vmofam::UID_LIMIT);
}

/// A long random sequence against the reference: stores, write-outs, answers in any order (some failing), touches and read-backs, with the swap identity
/// checked after every step.
fn run(seed: u64, steps: u64, early_free: bool) {
    const PAGES: u64 = 20;
    let mut w = world();
    let mut rng = Rng::new(seed);
    let id = w.vmo(PAGES, 1);
    let mut model: Vec<u8> = (0..PAGES).map(|p| 1u8.wrapping_add(p as u8)).collect();
    for step in 0..steps {
        let p = rng.below(PAGES);
        match rng.below(7) {
            6 => {
                w.decommit(id, p);
                model[p as usize] = 0;
            }
            0 => {
                let v = rng.below(256) as u8;
                w.write(id, p, v);
                model[p as usize] = v;
            }
            1 | 2 => {
                if let Some(idx) = w.out(id, p) {
                    let _ = idx;
                    if early_free {
                        // the negative control: the frame is let go with the request, before the pager answered, and then the write fails
                        let (_, local, _, _) = w.pending[w.pending.len() - 1];
                        let slot = AREA << kcore::job::SWAP_AREA_SHIFT | local;
                        let pfn = w.vmos.swap_transit_frame(id, p).unwrap();
                        assert!(w.vmos.swap_commit(id, p, pfn, slot));
                        w.mm.db.dec(pfn).unwrap();
                        let (idx, _, _, _) = w.pending.remove(w.pending.len() - 1);
                        // (the window page is the harness's to free: the real code frees it when the answer comes)
                        let mut one = Single::new(&mut w.mm, &mut w.vmos, &mut w.jobs);
                        let _ =
                            kcore::swap::out_done(&mut one, w.swap.as_mut().unwrap(), idx, false);
                    }
                }
            }
            3 => {
                if !w.pending.is_empty() {
                    let n = rng.below(w.pending.len() as u64) as usize;
                    let ok = !rng.chance(12);
                    let _ = w.answer(n, ok);
                }
            }
            _ => {
                let got = w.read(id, p);
                assert_eq!(
                    got, model[p as usize],
                    "page {p} at step {step} (seed {seed})"
                );
            }
        }
        if !early_free {
            w.audit();
        }
    }
    while !w.pending.is_empty() {
        w.answer(0, true);
    }
    for p in 0..PAGES {
        let got = w.read(id, p);
        assert_eq!(got, model[p as usize], "page {p} at the end (seed {seed})");
    }
}

#[test]
fn random_sequences_match_the_reference() {
    for seed in 1..=(if cfg!(miri) { 4 } else { 40 }) {
        run(seed, 600, false);
    }
}

/// The negative control: a frame freed before the pager acknowledged the write loses the page when the write fails. The model must see it.
#[test]
#[should_panic(expected = "at step")]
fn freeing_the_frame_before_the_ack_loses_the_page() {
    for seed in 1..=8 {
        run(seed, 600, true);
    }
}

/// A VMO closed while the write of one of its pages is in flight leaves nothing behind: the answer finds the page gone, the slot goes back, no frame is
/// lost, and nothing is freed twice (T324 review: the frame belongs to no index once the page is gone).
#[test]
fn a_vmo_closed_with_a_write_in_flight_leaks_nothing() {
    let mut w = world();
    let frames_before = w.mm.db.free_count();
    let id = w.vmo(4, 3);
    assert!(w.out(id, 1).is_some());
    w.vmos.release(&mut w.mm, &mut w.jobs, id).unwrap();
    assert_eq!(w.jobs.swap_used(), 1, "the write still holds its slot");
    assert_eq!(w.answer(0, true), Outcome::Kept, "the page went");
    assert_eq!(w.jobs.swap_used(), 0);
    w.audit();
    assert_eq!(w.mm.db.free_count(), frames_before);
}

/// VID1 (OD415): the write-out names its VMO by `VmoRef`. (The ids of the store carry a generation, so the old id is dead here whatever the uid; the
/// stale-uid-at-a-live-id case is `vmo_ref.rs`'s, through the same `fam`.) When the VMO is released and another is made in its place (another uid) before the answer, the answer
/// finds the page gone: `Kept`, the slot back, and the new VMO at that id is not touched (its page is not "committed to swap" by the old write).
#[test]
fn an_answer_for_a_released_vmo_whose_place_is_made_again_touches_nothing_of_the_new_one() {
    let mut w = world();
    let id = w.vmo(4, 3);
    let old = w.vmos.vr(id);
    assert!(w.out(id, 1).is_some());
    w.vmos.release(&mut w.mm, &mut w.jobs, id).unwrap();
    let again = w.vmo(4, 50);
    assert_ne!(again, id, "(the store's ids carry a generation: the slot is the same place, the id is not; the uid is the check that holds either way)");
    let new = w.vmos.vr(again);
    assert_ne!(new.uid, old.uid, "and its uid is another");
    let held = w.vmos.frames_held();
    assert_eq!(
        w.answer(0, true),
        Outcome::Kept,
        "the page went with its VMO"
    );
    assert_eq!(w.jobs.swap_used(), 0, "the slot is back");
    assert_eq!(
        w.vmos.swapped_pages(),
        0,
        "the new VMO's page 1 was not given to the old slot"
    );
    assert_eq!(w.vmos.frames_held(), held, "no frame of the new VMO moved");
    assert_eq!(w.read(again, 1), 51, "and its page reads as it was written");
    w.audit();
}

/// A VMO closed between the begin of a write-out and its stage: the pin alone held the frame, the stage gives the write-out up and frees it.
#[test]
fn a_vmo_closed_between_begin_and_stage_frees_the_frame_at_the_stage() {
    let mut w = world();
    let frames_before = w.mm.db.free_count();
    let id = w.vmo(4, 3);
    let vr_23504 = w.vmos.vr(id);
    let mut one = Single::new(&mut w.mm, &mut w.vmos, &mut w.jobs);
    let pfn = kcore::swap::out_begin(&mut one, vr_23504, 2).unwrap();
    assert!(
        kcore::swap::staging() >= 1,
        "the write-out is between its begin and its stage"
    );
    w.vmos.release(&mut w.mm, &mut w.jobs, id).unwrap();
    let vr_24226 = vr_23504;
    let mut one = Single::new(&mut w.mm, &mut w.vmos, &mut w.jobs);
    assert_eq!(
        kcore::swap::out_stage(&mut one, w.swap.as_mut().unwrap(), vr_24226, 2, pfn),
        Stage::GivenUp
    );
    assert_eq!(w.jobs.swap_used(), 0);
    assert_eq!(w.mm.db.free_count(), frames_before);
}

/// A page in transit is never mapped by a fault-around, and a decommit takes it (the write-out is over).
#[test]
fn a_page_in_transit_is_not_for_fault_around_and_a_decommit_ends_it() {
    let mut w = world();
    let id = w.vmo(4, 3);
    assert!(w.out(id, 1).is_some());
    assert!(w.vmos.swap_transit_frame(id, 1).is_some());
    assert!(
        w.vmos.neighbour_frame(id, 1).is_none(),
        "not for a fault-around"
    );
    assert!(w.vmos.neighbour_frame(id, 2).is_some());
    w.decommit(id, 1);
    assert!(w.vmos.swap_transit_frame(id, 1).is_none());
    assert_eq!(w.read(id, 1), 0);
    assert_eq!(w.answer(0, true), Outcome::Kept);
    w.audit();
}

/// A mapping (or any other holder) of a frame whose write was staged keeps it: the acknowledgement does not free a frame that someone holds.
#[test]
fn a_frame_someone_holds_is_kept_at_the_acknowledgement() {
    let mut w = world();
    let id = w.vmo(4, 3);
    assert!(w.out(id, 1).is_some());
    let pfn = w.vmos.swap_transit_frame(id, 1).unwrap();
    w.mm.db.inc(pfn).unwrap(); // (a fault-around's mapping)
    assert_eq!(w.answer(0, true), Outcome::Kept);
    w.mm.db.dec(pfn).unwrap();
    assert_eq!(w.read(id, 1), 3u8.wrapping_add(1));
    w.audit();
}

/// A SNAPSHOT of a VMO with a write-out under way ends it: the frame is the hidden node's, the answer finds the page where it was not and keeps it, and the
/// child reads what the source held (T324 review: the transit followed the index into the hidden node and the page was never chosen again).
#[test]
fn a_snapshot_ends_a_write_out_under_way() {
    let mut w = world();
    let id = w.vmo(4, 50);
    assert!(w.out(id, 1).is_some());
    w.vmos.reserve_n(2).unwrap();
    let child = w
        .vmos
        .child_prepare(
            &mut w.jobs,
            id,
            0,
            4,
            w.job,
            ChildMode::Snapshot,
            w.vmos.host_uids(2),
        )
        .unwrap();
    w.vmos
        .child_attach(&mut w.jobs, child.id, id, 0, 4, ChildMode::Snapshot);
    assert_eq!(
        w.answer(0, true),
        Outcome::Kept,
        "the frame is the hidden node's"
    );
    w.write(id, 1, 99);
    assert_eq!(w.read(child.id, 1), 51);
    assert_eq!(w.read(id, 1), 99);
    w.audit();
}
