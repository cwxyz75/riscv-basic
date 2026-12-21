//! AVR6 (PG4): the starved states of a swap read, on the **real** rules (`ksys::pager::pager_flush_as`, `ksys::swap::swap_answer`, `starved_unit_flush`,
//! `swap_slots_taken`, `kcore::swap`) over the host's frames, VMOs, pagers and areas. The suite's boots cannot make a machine with no free frame (a user program is
//! refused at the commit first), so S4 and S5 are shown here; the suite has S3 and S8.
//!
//! * **S5** no frame, nothing in flight: the reader of a page out on swap is ended NO_MEMORY **at once** by the thread beginning its own wait, and a flush that is
//!   no waiter's (a swap pager's answer, say) queues the memory worker's unit instead, whose flush ends it; nothing stays registered.
//! * **S4, two areas**: the reader is on area A with no frame; a write is in flight on area B, whose frame is the only one that can come free; the reader waits;
//!   the answer **on B** begins the read **on A**; answered, the reader is ended Ok. Negative control `fault-swap-flush-own-only`: only the answering area is
//!   flushed, the reader never begins.
//! * **S8** a decommit of the page ends the wait with "look again", and the area's waiters behind it are flushed.
//!
//! Mutation checks: `fault-swap-keep-s5` (S5 keeps its waiter) fails the first, `fault-swap-flush-own-only` the second.
//!
//!   cargo test -p ksys --test swap_flush
use abi::rights::Rights;
use abi::status::Status;
use abi::Handle;
use kcore::aspace::{AddressSpace, PagerNeed, VmoRef, Vmos};
use kcore::frame::FrameDb;
use kcore::ipc;
use kcore::job::{JobId, Jobs, Limits};
use kcore::object::ObjId;
use kcore::pager::WaitNode;
use kcore::pagetable::PageTable;
use kcore::swap::{self as ks, Area, Stage};
use kcore::vmofam::Single;
use kcore::Mm;
use ksys::pager::*;
use ksys::{Process, UserState};
use std::sync::Mutex;

mod common;
use common::FakeMem;

/// The areas' table and the counts of writes in flight are statics of the process: one test at a time.
static ONE_AT_A_TIME: Mutex<()> = Mutex::new(());

struct Pg {
    id: u64,
    obj: ObjId,
    slot: usize,
}

struct W {
    mm: Mm<FakeMem>,
    vmos: Vmos,
    jobs: Jobs,
    _us: UserState,
    env: HostEnv,
    job: JobId,
    pagers: Vec<Pg>,
    frames: Vec<u64>,
}

fn new_process(mm: &mut Mm<FakeMem>, kernel: &PageTable, pid: u64) -> Process {
    let mut space = AddressSpace::new(PageTable::new_with_kernel_half(mm, kernel).unwrap());
    space.set_owner_fresh(pid);
    ksys::Process::new(
        ksys::ProcParts {
            aspace: std::sync::Arc::new(klock::aslock::AsCell::new(pid, space)),
            handles: kcore::fbox::FBox::try_new(klock::htcell::HtCell::standalone(0, 1 << 16))
                .expect("a handle table"),
            job: JobId::ROOT,
            obj: None,
            detached: false,
            clock: 0,
        },
        ksys::ProcInner {
            ..Default::default()
        },
    )
    .started_with(
        kcore::asid::AsTag { asid: 1, gen: 1 },
        ksys::ProcState::Running,
    )
}

/// A host machine with `areas` swap areas of a window of 2 pages each and 64 slots, each its own pager.
fn world(areas: usize) -> W {
    let mut mm = Mm {
        db: FrameDb::new(3000, 400),
        mem: FakeMem::default(),
    };
    let kernel = PageTable::new(&mut mm).unwrap();
    let mut us = UserState::new();
    ksys::put_process(&us.shared.procs, 1, new_process(&mut mm, &kernel, 1));
    let mut jobs = Jobs::new();
    let job = jobs.create(JobId::ROOT, Limits::UNLIMITED).unwrap();
    let mut pagers = Vec::new();
    for _ in 0..areas {
        let (h, _chan) = pager_create(&mut us, &mut jobs, 1, [0; 6]).unwrap();
        let p = us.shared.procs.get(&1).unwrap();
        let (id, obj) =
            ipc::pager_ref_of(&us.shared.reg, &p.handles, Handle(h), Rights::NONE).unwrap();
        pagers.push(Pg { id, obj, slot: 0 });
    }
    let env = HostEnv::new(&us, &jobs);
    let mut w = W {
        mm,
        vmos: Vmos::new(),
        jobs,
        _us: us,
        env,
        job,
        pagers,
        frames: Vec::new(),
    };
    for i in 0..areas {
        w.attach(i);
    }
    w
}

impl W {
    /// Area `i`: its ledger entry, its window (2 pinned frames), its slot of the areas' table, into its pager's body.
    fn attach(&mut self, i: usize) {
        let (id, obj) = (self.pagers[i].id, self.pagers[i].obj);
        let mut win = Vec::new();
        for _ in 0..2 {
            let f = self.mm.db.alloc().unwrap();
            self.mm.db.pin(f).unwrap();
            win.push(f);
        }
        let mut area = Area::new(id, VmoRef { id: 0, uid: 0 }, win).unwrap();
        assert_eq!(
            self.jobs.swap_attach(id, 64, None),
            kcore::job::SwapAttach::Ok
        );
        let slot = ks::area_claim(obj).expect("a slot");
        area.slot = slot;
        ipc::with_pager(self.env.reg(), obj, |p| {
            p.area = Some(Box::new(area));
        })
        .unwrap();
        ks::area_publish(slot, id);
        self.pagers[i].slot = slot;
    }

    /// A VMO of `pages` committed pages, each written.
    fn vmo(&mut self, pages: u64) -> VmoRef {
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
            self.vmos
                .write(&mut self.mm, &mut self.jobs, id.id, p * 4096, &[7u8; 64])
                .unwrap();
        }
        self.vmos.vr(id.id)
    }

    /// Page `page` of `vmo` begun and staged for a write on area `a`; the request counts as sent. The window index.
    fn stage(&mut self, a: usize, vmo: VmoRef, page: u64) -> usize {
        self.stage_as(a, vmo, page, true)
    }

    /// As `stage`, the request counted as sent or not.
    fn stage_as(&mut self, a: usize, vmo: VmoRef, page: u64, sent: bool) -> usize {
        let (mm, vmos, jobs) = (&mut self.mm, &mut self.vmos, &mut self.jobs);
        // (the pager's lock first, then the family's: the kernel's order)
        let st = ipc::with_pager(self.env.reg(), self.pagers[a].obj, |p| {
            let mut one = Single::new(mm, vmos, jobs);
            let pfn = kcore::swap::out_begin(&mut one, vmo, page).expect("a page to take");
            let area = p.area.as_deref_mut().unwrap();
            let st = kcore::swap::out_stage(&mut one, area, vmo, page, pfn);
            if let (Stage::Staged { idx, .. }, true) = (&st, sent) {
                area.mark_sent(*idx);
            }
            st
        })
        .unwrap();
        match st {
            Stage::Staged { idx, .. } => idx,
            other => panic!("staged: {other:?}"),
        }
    }

    /// The swap pager's answer (`swap_done` with status 0) on area `a`.
    fn answer(&mut self, a: usize, idx: usize) -> Result<(), Status> {
        let mut one = Single::new(&mut self.mm, &mut self.vmos, &mut self.jobs);
        ksys::swap::swap_answer(
            &mut self.env,
            &mut one,
            PagerRef {
                id: self.pagers[a].id,
                obj: self.pagers[a].obj,
            },
            idx,
            Ok(Status::Ok),
        )
    }

    /// Every frame the database has, taken: the machine has no free frame.
    fn exhaust(&mut self) {
        while let Some(f) = self.mm.db.alloc() {
            self.frames.push(f);
        }
    }

    /// A reader of page `page` of `vmo` (out on area `a`) begins its wait: registered, then its flush as a thread beginning its own wait.
    fn read(&mut self, a: usize, vmo: VmoRef, page: u64, tid: u64) -> Box<WaitNode> {
        let need = PagerNeed {
            pager: u32::try_from(self.pagers[a].id).unwrap(),
            vmo,
            page,
            pages: 1,
        };
        let node = Box::new(WaitNode::new(tid, vmo, page));
        let mut one = Single::new(&mut self.mm, &mut self.vmos, &mut self.jobs);
        let b = pager_wait_begin(&self.env, &mut one, &node, need, self.pagers[a].obj);
        assert_eq!(b, Begin::Linked);
        pager_flush_as(
            &mut self.env,
            &mut one,
            self.pagers[a].obj,
            Finder::Waiter {
                prio: 3,
                in_call: true,
            },
        );
        node
    }

    /// [`W::read`] of a call that needs a run of `run` pages from `page` (T389: `pager_supply`'s source).
    fn read_run(&mut self, a: usize, vmo: VmoRef, page: u64, tid: u64, run: u32) -> Box<WaitNode> {
        let need = PagerNeed {
            pager: u32::try_from(self.pagers[a].id).unwrap(),
            vmo,
            page,
            pages: run,
        };
        let mut node = Box::new(WaitNode::new(tid, vmo, page));
        node.set_run(run);
        let mut one = Single::new(&mut self.mm, &mut self.vmos, &mut self.jobs);
        let b = pager_wait_begin(&self.env, &mut one, &node, need, self.pagers[a].obj);
        assert_eq!(b, Begin::Linked);
        pager_flush_as(
            &mut self.env,
            &mut one,
            self.pagers[a].obj,
            Finder::Waiter {
                prio: 3,
                in_call: true,
            },
        );
        node
    }

    /// The waiters registered on area `a`'s pager.
    fn waiters(&self, a: usize) -> usize {
        ipc::with_pager(self.env.reg(), self.pagers[a].obj, |p| {
            let mut n = 0;
            self.env
                .list(&mut p.waiters, &mut |l| n = kcore::pager::count(l));
            n
        })
        .unwrap()
    }

    /// The read in flight for `page` of `vmo` on area `a`, if one.
    fn read_io(&self, a: usize, vmo: VmoRef, page: u64) -> Option<usize> {
        ipc::with_pager(self.env.reg(), self.pagers[a].obj, |p| {
            p.area.as_deref().and_then(|ar| ar.find_read(vmo, page))
        })
        .flatten()
    }
    /// A waiter linked straight into area `a`'s index (no look at the page: for pages that are gone, for a priority), unsent.
    fn link_raw(&mut self, a: usize, node: &WaitNode) {
        let env = &self.env;
        ipc::with_pager(env.reg(), self.pagers[a].obj, |p| {
            env.list(&mut p.waiters, &mut |l| {
                let _ = kcore::pager::link(l, klock::waitlist::WaitIndex::id_of(node));
            });
        })
        .unwrap();
    }

    /// One frame given back to the machine (after `exhaust`).
    fn free_one_frame(&mut self) {
        let f = self.frames.pop().expect("a frame held");
        let _ = self.mm.db.dec(f);
    }

    /// `pager_flush_as(.., Flush)` of area `a`.
    fn flush(&mut self, a: usize) {
        let mut one = Single::new(&mut self.mm, &mut self.vmos, &mut self.jobs);
        pager_flush_as(&mut self.env, &mut one, self.pagers[a].obj, Finder::Flush);
    }
}

impl Drop for W {
    fn drop(&mut self) {
        for p in &self.pagers {
            ks::area_clear(p.slot);
        }
    }
}

#[test]
fn a_read_with_no_frame_and_nothing_in_flight_is_no_memory_at_once() {
    let _g = ONE_AT_A_TIME.lock().unwrap_or_else(|e| e.into_inner());
    let mut w = world(1);
    let v = w.vmo(4);
    let idx = w.stage(0, v, 1);
    w.answer(0, idx).unwrap();
    assert_eq!(w.vmos.swapped_pages(), 1, "page 1 is out on swap");
    assert_eq!(ks::writes_all(), 0);
    w.exhaust();
    // the thread beginning its own wait: its pass wrote nothing out (the host env's pass is nothing), no write is in flight: NO_MEMORY at once
    let ends = kcore::starved::S5_ENDS.load(std::sync::atomic::Ordering::Relaxed);
    let node = w.read(0, v, 1, 10);
    assert_eq!(
        kcore::starved::S5_ENDS.load(std::sync::atomic::Ordering::Relaxed),
        ends + 1,
        "it was the starved entry's S5 branch that ended it"
    );
    assert_eq!(
        node.result().map(|r| r.map_err(|e| e.code())),
        Some(Err(Status::NoMemory.code())),
        "the reader is ended NO_MEMORY at once"
    );
    assert_eq!(w.waiters(0), 0, "nothing stays registered");
    assert_eq!(ks::reads_all(), 0, "no read was begun");
}

#[test]
fn a_flush_that_is_no_waiters_leaves_it_to_the_memory_workers_unit() {
    let _g = ONE_AT_A_TIME.lock().unwrap_or_else(|e| e.into_inner());
    let mut w = world(1);
    let v = w.vmo(4);
    let idx = w.stage(0, v, 1);
    w.answer(0, idx).unwrap();
    // the reader is registered with a frame to be had (it has not flushed yet), then the machine runs out
    let need = PagerNeed {
        pager: u32::try_from(w.pagers[0].id).unwrap(),
        vmo: v,
        page: 1,
        pages: 1,
    };
    let node = Box::new(WaitNode::new(11, v, 1));
    {
        let mut one = Single::new(&mut w.mm, &mut w.vmos, &mut w.jobs);
        assert_eq!(
            pager_wait_begin(&w.env, &mut one, &node, need, w.pagers[0].obj),
            Begin::Linked
        );
    }
    w.exhaust();
    {
        // (a swap pager's answer on this area, say: a flush that is no waiter's)
        let mut one = Single::new(&mut w.mm, &mut w.vmos, &mut w.jobs);
        pager_flush_as(&mut w.env, &mut one, w.pagers[0].obj, Finder::Flush);
    }
    assert_eq!(node.result(), None, "it waits for the unit");
    assert!(
        ks::is_starved(w.pagers[0].slot),
        "the area is marked starved"
    );
    {
        let mut one = Single::new(&mut w.mm, &mut w.vmos, &mut w.jobs);
        ksys::swap::starved_unit_flush(&mut w.env, &mut one);
    }
    assert_eq!(
        node.result().map(|r| r.map_err(|e| e.code())),
        Some(Err(Status::NoMemory.code())),
        "the unit's flush ends it NO_MEMORY"
    );
    assert_eq!(w.waiters(0), 0);
    assert!(!ks::is_starved(w.pagers[0].slot), "and the mark is gone");
}

#[test]
fn a_write_answered_on_another_area_begins_the_starved_read() {
    let _g = ONE_AT_A_TIME.lock().unwrap_or_else(|e| e.into_inner());
    let mut w = world(2);
    let v = w.vmo(4);
    // page 0 is out on area 0 (the reader's), page 1's write is in flight on area 1: its frame is the only one that can come free
    let i0 = w.stage(0, v, 0);
    w.answer(0, i0).unwrap();
    let i1 = w.stage(1, v, 1);
    assert_eq!(ks::writes_all(), 1);
    w.exhaust();
    let node = w.read(0, v, 0, 12);
    assert_eq!(
        node.result(),
        None,
        "a write is in flight: the reader waits for its answer"
    );
    assert!(ks::is_starved(w.pagers[0].slot));
    assert_eq!(w.read_io(0, v, 0), None, "no read was begun");
    // the answer on the OTHER area frees the frame and flushes every marked area
    let other = kcore::starved::OTHER_FLUSHES.load(std::sync::atomic::Ordering::Relaxed);
    w.answer(1, i1).unwrap();
    assert_eq!(
        kcore::starved::OTHER_FLUSHES.load(std::sync::atomic::Ordering::Relaxed),
        other + 1,
        "area 0 was flushed by the answer on area 1"
    );
    let r = w
        .read_io(0, v, 0)
        .expect("the answer on area 1 began the read on area 0");
    assert_eq!(node.result(), None, "the read is in flight");
    // (the swap pager reads it and answers: the page is back and the reader ends Ok)
    ipc::with_pager(w.env.reg(), w.pagers[0].obj, |p| {
        p.area.as_deref_mut().unwrap().mark_sent(r)
    })
    .unwrap();
    w.answer(0, r).unwrap();
    assert_eq!(
        node.result().map(|r| r.is_ok()),
        Some(true),
        "the reader is ended Ok"
    );
    assert_eq!(w.waiters(0), 0);
    assert_eq!(ks::writes_all(), 0);
}

#[test]
fn a_decommit_ends_the_wait_for_a_swapped_page_and_flushes_the_waiters_behind() {
    let _g = ONE_AT_A_TIME.lock().unwrap_or_else(|e| e.into_inner());
    let mut w = world(1);
    let v = w.vmo(4);
    for p in [0u64, 1] {
        let i = w.stage(0, v, p);
        w.answer(0, i).unwrap();
    }
    // a write in flight keeps the readers waiting for a frame (S4) with the machine out of frames
    let i2 = w.stage(0, v, 2);
    w.exhaust();
    let (a, b) = (w.read(0, v, 0, 20), w.read(0, v, 1, 21));
    assert_eq!((a.result(), b.result()), (None, None));
    kcore::swap::waiting_enter();
    kcore::swap::waiting_enter();
    // a frame comes free with **no event of the area's** (the decommit's own flush is the only thing that can find it)
    w.free_one_frame();
    // page 0's slot is taken away (a decommit): its waiter looks again, and the area is flushed
    {
        let mut one = Single::new(&mut w.mm, &mut w.vmos, &mut w.jobs);
        ksys::swap::swap_slots_taken(&mut w.env, &mut one, v, (0, 1));
    }
    kcore::swap::waiting_leave();
    kcore::swap::waiting_leave();
    assert_eq!(
        a.result().map(|r| r.is_ok()),
        Some(true),
        "the wait for the page ended: look again"
    );
    assert_eq!(
        b.result(),
        None,
        "the other page's reader still waits for its read"
    );
    // (the flush the call made begins the read of the waiter behind: no other event was there for it)
    let r = w
        .read_io(0, v, 1)
        .expect("the decommit's flush began the next waiter's read");
    w.answer(0, i2).unwrap();
    ipc::with_pager(w.env.reg(), w.pagers[0].obj, |p| {
        p.area.as_deref_mut().unwrap().mark_sent(r)
    })
    .unwrap();
    w.answer(0, r).unwrap();
    assert_eq!(
        b.result().map(|r| r.is_ok()),
        Some(true),
        "and it is ended Ok"
    );
}

#[test]
fn a_read_refused_for_no_memory_ends_its_waiters_at_once() {
    let _g = ONE_AT_A_TIME.lock().unwrap_or_else(|e| e.into_inner());
    let mut w = world(1);
    let v = w.vmo(4);
    let idx = w.stage(0, v, 1);
    w.answer(0, idx).unwrap();
    // the request cannot be written for a reason that is neither a full channel nor a closed one: no tick would ever try it again
    w.env.refuse_writes = Some(Status::NoMemory);
    let node = w.read(0, v, 1, 30);
    assert_eq!(
        node.result().map(|r| r.map_err(|e| e.code())),
        Some(Err(Status::NoMemory.code())),
        "the reader is ended NO_MEMORY at once"
    );
    assert_eq!(w.waiters(0), 0);
    assert_eq!(w.read_io(0, v, 1), None, "the read was taken off the area");
    assert_eq!(ks::reads_all(), 0);
}

#[test]
fn a_write_refused_for_bad_state_goes_back_and_wakes_what_waited_for_it() {
    let _g = ONE_AT_A_TIME.lock().unwrap_or_else(|e| e.into_inner());
    let mut w = world(1);
    let v = w.vmo(4);
    let _idx = w.stage_as(0, v, 2, false);
    assert_eq!(ks::writes_all(), 1);
    w.env.refuse_writes = Some(Status::BadState);
    {
        let mut one = Single::new(&mut w.mm, &mut w.vmos, &mut w.jobs);
        pager_flush_as(&mut w.env, &mut one, w.pagers[0].obj, Finder::Flush);
    }
    assert_eq!(ks::writes_all(), 0, "the write was undone: none in flight");
    assert_eq!(w.vmos.swapped_pages(), 0, "the page kept its frame");
    assert_eq!(w.read_io(0, v, 2), None);
}

/// A flusher turned away while an area's claim is held (a reader's flush that came for room) is told to the holder, whose write was refused before that room
/// was made: it looks again, once (the rule AVR1 gave the pagers' waiters, `kcore::pager::claim`). Without it the request stays unsent with nobody to flush it and
/// the slot's write is never answered: `committed_memory_beyond_ram_survives_on_swap` stalled 30 s with 4 writes in flight and its slots out of balance (run
/// 50488944029, T382). Negative control `fault-area-no-again`.
#[test]
fn a_flusher_turned_away_from_an_areas_claim_makes_the_holder_look_again() {
    let _g = ONE_AT_A_TIME.lock().unwrap_or_else(|e| e.into_inner());
    let mut w = world(1);
    let v = w.vmo(4);
    let idx = w.stage_as(0, v, 2, false);
    // the first write is refused (full): the mark is stored, the second try is refused too, and while it is refused a reader's flush comes, finds the claim held and
    // is turned away: only the holder can write the request now
    w.env.full_for = 2;
    let obj = w.pagers[0].obj;
    let calls = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let c2 = calls.clone();
    w.env.race = Some(Box::new(move |env: &mut HostEnv| {
        if c2.fetch_add(1, std::sync::atomic::Ordering::SeqCst) == 1 {
            let turned = ipc::with_pager(env.reg(), obj, |p| {
                p.area.as_deref_mut().unwrap().claim().is_none()
            })
            .unwrap();
            assert!(turned, "the claim is held");
        }
    }));
    w.flush(0);
    let unsent = ipc::with_pager(w.env.reg(), w.pagers[0].obj, |p| {
        p.area.as_deref().unwrap().has_unsent()
    })
    .unwrap();
    assert!(
        !unsent,
        "the holder wrote the request the turned-away flusher could not"
    );
    w.answer(0, idx).unwrap();
    assert_eq!(ks::writes_all(), 0);
}

#[test]
fn a_refused_area_write_is_abandoned_in_its_claim() {
    let _g = ONE_AT_A_TIME.lock().unwrap_or_else(|e| e.into_inner());
    let mut w = world(1);
    let v = w.vmo(4);
    let idx = w.stage_as(0, v, 2, false);
    assert_eq!(ks::writes_all(), 1);
    // the write is refused for a reason no read will clear; in the window where the claim might be let go, a second flusher claims and writes what it can
    w.env.refuse_once = Some(Status::NoMemory);
    let raced = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let r2 = raced.clone();
    let obj = w.pagers[0].obj;
    w.env.race = Some(Box::new(move |env: &mut HostEnv| {
        let got = ipc::with_pager(env.reg(), obj, |p| {
            let end = p.end_obj;
            p.area
                .as_deref_mut()
                .and_then(|a| a.claim().map(|(i, io)| (i, io.seq, end)))
        })
        .flatten();
        if let Some((i, seq, end)) = got {
            env.write(end, &[0u8; 40]).unwrap();
            ipc::with_pager(env.reg(), obj, |p| {
                p.area.as_deref_mut().unwrap().claim_done(i, seq, true)
            })
            .unwrap();
            r2.store(i + 1, std::sync::atomic::Ordering::SeqCst);
        }
    }));
    w.flush(0);
    assert_eq!(
        raced.load(std::sync::atomic::Ordering::SeqCst),
        0,
        "no other flusher could claim the request while the refusal was taken: it was never written twice"
    );
    assert_eq!(w.read_io(0, v, 2), None);
    let gone = ipc::with_pager(w.env.reg(), w.pagers[0].obj, |p| {
        p.area.as_deref().unwrap().io(idx).is_none()
    })
    .unwrap();
    assert!(gone, "the I/O is off the area's table");
    assert_eq!(ks::writes_all(), 0);
    assert_eq!(w.vmos.swapped_pages(), 0, "the page kept its frame");
}

#[test]
fn a_flush_ends_more_pages_than_its_step_budget() {
    let _g = ONE_AT_A_TIME.lock().unwrap_or_else(|e| e.into_inner());
    let mut w = world(1);
    let v = w.vmo(4);
    // 5000 waiters for pages that are gone (the VMO has four): each takes a step of the flush to end
    let nodes: Vec<Box<WaitNode>> = (0..5000u64)
        .map(|i| Box::new(WaitNode::new(1000 + i, v, 100 + i)))
        .collect();
    for n in &nodes {
        w.link_raw(0, n);
    }
    assert_eq!(w.waiters(0), 5000);
    w.flush(0);
    assert_eq!(
        w.waiters(0),
        0,
        "one flush ended every waiter, past its step budget"
    );
    assert!(nodes.iter().all(|n| n.result().is_some()));
    assert!(
        w.env.betweens >= 1,
        "with a preemption point where the budget ran out"
    );
}

#[test]
fn the_fresh_try_is_per_page() {
    use kcore::starved::{Entry, Next, Who};
    let mut e = Entry::default();
    assert_eq!(e.decide(Who::Worker, 0, (1, 1)), Next::Retry);
    assert_eq!(
        e.decide(Who::Worker, 0, (1, 2)),
        Next::Retry,
        "another page has its own one more try"
    );
    assert_eq!(e.decide(Who::Worker, 0, (1, 2)), Next::NoMemory);
}

/// The S5 end's look under the pager's `OBJ` has four terms (`alive`, no read begun, no write in flight, the page still out at its slot): each is made false by a race
/// hook between the entry's decision and the end, and the waiter is not ended NO_MEMORY.
#[derive(Clone, Copy)]
enum Race {
    Dies,
    ReadBegun,
    WriteBegun,
    PageGone,
}

fn s5_race(which: Race) {
    let _g = ONE_AT_A_TIME.lock().unwrap_or_else(|e| e.into_inner());
    let mut w = world(1);
    let v = w.vmo(4);
    let idx = w.stage(0, v, 1);
    w.answer(0, idx).unwrap();
    w.exhaust();
    // between the entry's decision (S5) and the end, the area changes under the reader
    let obj = w.pagers[0].obj;
    let put = std::sync::Arc::new(std::sync::Mutex::new(None::<usize>));
    let put2 = put.clone();
    w.env.race = Some(Box::new(move |env: &mut HostEnv| {
        ipc::with_pager(env.reg(), obj, |p| match which {
            Race::Dies => p.alive = false,
            Race::PageGone => p.id = p.id.wrapping_add(1),
            Race::ReadBegun | Race::WriteBegun => {
                let kind = if matches!(which, Race::ReadBegun) {
                    kcore::swap::Kind::Read
                } else {
                    kcore::swap::Kind::Write
                };
                let io = kcore::swap::Io {
                    kind,
                    vmo: v,
                    page: 1,
                    slot: 0,
                    pfn: 0,
                    sent: kcore::swap::IO_SENT,
                    seq: 0,
                };
                let mut got = put2.lock().unwrap();
                if got.is_none() {
                    *got = p.area.as_deref_mut().unwrap().put_for_test(io);
                }
            }
        })
        .unwrap();
    }));
    let id = ipc::with_pager(w.env.reg(), obj, |p| p.id).unwrap();
    let node = w.read(0, v, 1, 60);
    assert_ne!(
        node.result(),
        Some(Err(Status::NoMemory)),
        "a decision that no longer holds ends nobody NO_MEMORY"
    );
    w.env.race = None;
    ipc::with_pager(w.env.reg(), obj, |p| {
        p.alive = true;
        p.id = id;
        if let Some(i) = put.lock().unwrap().take() {
            p.area.as_deref_mut().unwrap().take_for_test(i);
        }
    })
    .unwrap();
    let _ = w.waiters(0);
    // (the waiter is still linked: take it off for the drop)
    ipc::with_pager(w.env.reg(), obj, |p| {
        w.env.list(&mut p.waiters, &mut |l| {
            let _ = klock::waitlist::WaitIndex::remove_own(l, &node);
        })
    })
    .unwrap();
}

#[test]
fn s5_rechecks_under_the_lock() {
    s5_race(Race::Dies);
}

#[test]
fn s5_rechecks_that_no_read_has_begun() {
    s5_race(Race::ReadBegun);
}

#[test]
fn s5_rechecks_that_no_write_is_in_flight() {
    s5_race(Race::WriteBegun);
}

#[test]
fn s5_rechecks_that_the_page_is_still_out_on_swap() {
    s5_race(Race::PageGone);
}

/// More waiters of one page than a batch: the look is made in every hold, not the first. A race hook between the batches kills the pager: the batch after it is
/// not ended.
#[test]
fn s5_rechecks_in_every_batch() {
    let _g = ONE_AT_A_TIME.lock().unwrap_or_else(|e| e.into_inner());
    let mut w = world(1);
    let v = w.vmo(4);
    let idx = w.stage(0, v, 1);
    w.answer(0, idx).unwrap();
    w.exhaust();
    let batch = kcore::pager::BATCH as u64;
    let nodes: Vec<Box<WaitNode>> = (0..batch + 4)
        .map(|i| Box::new(WaitNode::new(200 + i, v, 1)))
        .collect();
    for n in &nodes[..nodes.len() - 1] {
        w.link_raw(0, n);
    }
    let obj = w.pagers[0].obj;
    // (the points: one before the end, then one after each full batch: the second is the one that kills)
    let seen = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let seen2 = seen.clone();
    w.env.race = Some(Box::new(move |env: &mut HostEnv| {
        if seen2.fetch_add(1, std::sync::atomic::Ordering::SeqCst) == 1 {
            ipc::with_pager(env.reg(), obj, |p| p.alive = false).unwrap();
        }
    }));
    // (the last waiter's wait begins and flushes as the thread's own: the end is its)
    let last = nodes.last().unwrap();
    let need = PagerNeed {
        pager: u32::try_from(w.pagers[0].id).unwrap(),
        vmo: v,
        page: 1,
        pages: 1,
    };
    {
        let mut one = Single::new(&mut w.mm, &mut w.vmos, &mut w.jobs);
        assert_eq!(
            pager_wait_begin(&w.env, &mut one, last, need, obj),
            Begin::Linked
        );
        pager_flush_as(
            &mut w.env,
            &mut one,
            obj,
            Finder::Waiter {
                prio: 3,
                in_call: true,
            },
        );
    }
    let ended = nodes.iter().filter(|n| n.result().is_some()).count();
    assert_eq!(
        ended, batch as usize,
        "the first batch was ended, the second was not: the pager died between them"
    );
    w.env.race = None;
    ipc::with_pager(w.env.reg(), obj, |p| {
        p.alive = true;
        w.env.list(&mut p.waiters, &mut |l| {
            for n in &nodes {
                if n.result().is_none() {
                    let _ = klock::waitlist::WaitIndex::remove_own(l, n);
                }
            }
        })
    })
    .unwrap();
}

#[test]
fn the_starved_mark_carries_the_waiters_priority() {
    let _g = ONE_AT_A_TIME.lock().unwrap_or_else(|e| e.into_inner());
    let mut w = world(1);
    let v = w.vmo(4);
    for p in [1u64, 2] {
        let i = w.stage(0, v, p);
        w.answer(0, i).unwrap();
    }
    w.exhaust();
    let a = Box::new(WaitNode::with_prio(70, v, 1, 9));
    w.link_raw(0, &a);
    // a flush that is nobody's (an answer's, say) finds no frame for the waiter's read: the mark is the waiter's priority, not the finder's
    w.flush(0);
    assert!(ks::is_starved(w.pagers[0].slot));
    assert_eq!(ks::starved_best(), Some(9));
    // a waiter that joins the marked area lifts the mark
    let b = Box::new(WaitNode::with_prio(71, v, 2, 12));
    let need = PagerNeed {
        pager: u32::try_from(w.pagers[0].id).unwrap(),
        vmo: v,
        page: 2,
        pages: 1,
    };
    {
        let mut one = Single::new(&mut w.mm, &mut w.vmos, &mut w.jobs);
        assert_eq!(
            pager_wait_begin(&w.env, &mut one, &b, need, w.pagers[0].obj),
            Begin::Linked
        );
    }
    assert_eq!(ks::starved_best(), Some(12));
    let obj = w.pagers[0].obj;
    ipc::with_pager(w.env.reg(), obj, |p| {
        w.env.list(&mut p.waiters, &mut |l| {
            let _ = klock::waitlist::WaitIndex::remove_own(l, &a);
            let _ = klock::waitlist::WaitIndex::remove_own(l, &b);
        })
    })
    .unwrap();
}

#[test]
fn the_starved_mark_carries_the_best_of_the_waiters_linked_before_it() {
    let _g = ONE_AT_A_TIME.lock().unwrap_or_else(|e| e.into_inner());
    let mut w = world(1);
    let v = w.vmo(4);
    for p in [1u64, 2] {
        let i = w.stage(0, v, p);
        w.answer(0, i).unwrap();
    }
    w.exhaust();
    // two waiters linked before the area is marked: the flush claims the first (priority 1), and the second (priority 20) is behind it
    let a = Box::new(WaitNode::with_prio(72, v, 1, 1));
    let b = Box::new(WaitNode::with_prio(73, v, 2, 20));
    w.link_raw(0, &a);
    w.link_raw(0, &b);
    w.flush(0);
    assert!(ks::is_starved(w.pagers[0].slot));
    assert_eq!(
        ks::starved_best(),
        Some(20),
        "the mark carries the best of the area's waiters, not the claimed one's"
    );
    let obj = w.pagers[0].obj;
    ipc::with_pager(w.env.reg(), obj, |p| {
        w.env.list(&mut p.waiters, &mut |l| {
            let _ = klock::waitlist::WaitIndex::remove_own(l, &a);
            let _ = klock::waitlist::WaitIndex::remove_own(l, &b);
        })
    })
    .unwrap();
}

#[test]
fn the_starved_mark_falls_with_the_waiter_that_had_the_priority() {
    let _g = ONE_AT_A_TIME.lock().unwrap_or_else(|e| e.into_inner());
    let mut w = world(1);
    let v = w.vmo(4);
    for p in [1u64, 2] {
        let i = w.stage(0, v, p);
        w.answer(0, i).unwrap();
    }
    w.exhaust();
    // a real-time waiter links and leaves; a normal one stays: the mark's priority is the normal one's (inheritance, not a lift that outlives its cause)
    let rt = Box::new(WaitNode::with_prio(74, v, 1, 60));
    let normal = Box::new(WaitNode::with_prio(75, v, 2, 5));
    w.link_raw(0, &rt);
    w.link_raw(0, &normal);
    let obj = w.pagers[0].obj;
    ipc::with_pager(w.env.reg(), obj, |p| {
        w.env.list(&mut p.waiters, &mut |l| {
            let _ = klock::waitlist::WaitIndex::remove_own(l, &rt);
        })
    })
    .unwrap();
    w.flush(0);
    assert!(ks::is_starved(w.pagers[0].slot));
    assert_eq!(
        ks::starved_best(),
        Some(5),
        "the mark carries the best of the waiters that are linked now, not the best that ever was"
    );
    ipc::with_pager(w.env.reg(), obj, |p| {
        w.env.list(&mut p.waiters, &mut |l| {
            let _ = klock::waitlist::WaitIndex::remove_own(l, &normal);
        })
    })
    .unwrap();
}

#[test]
fn a_refused_write_wakes_room_waiters_and_flushes_other_starved_areas() {
    let _g = ONE_AT_A_TIME.lock().unwrap_or_else(|e| e.into_inner());
    let mut w = world(2);
    let v = w.vmo(4);
    // page 0 is out on area 1 (the reader's); a write on area 0 is in flight, and unsent
    let i = w.stage(1, v, 0);
    w.answer(1, i).unwrap();
    let _i0 = w.stage_as(0, v, 2, false);
    w.exhaust();
    // a room waiter on area 0, and a reader starved on area 1
    let room = Box::new(WaitNode::new(80, ks::ROOM_VMO, 0));
    {
        let need = PagerNeed {
            pager: u32::try_from(w.pagers[0].id).unwrap(),
            vmo: ks::ROOM_VMO,
            page: 0,
            pages: 1,
        };
        let mut one = Single::new(&mut w.mm, &mut w.vmos, &mut w.jobs);
        assert_eq!(
            pager_wait_begin(&w.env, &mut one, &room, need, w.pagers[0].obj),
            Begin::Linked
        );
    }
    let reader = w.read(1, v, 0, 81);
    assert_eq!((room.result(), reader.result()), (None, None));
    assert_eq!(w.read_io(1, v, 0), None);
    // a frame is free, and the only event is area 0's write being refused (a reason that is neither full nor closed)
    w.free_one_frame();
    w.env.refuse_once = Some(Status::BadState);
    w.flush(0);
    assert_eq!(ks::writes_all(), 0, "the write was undone");
    assert_eq!(
        room.result().map(|r| r.is_ok()),
        Some(true),
        "the room waiter looks again"
    );
    assert!(
        w.read_io(1, v, 0).is_some(),
        "the other area's starved reader was flushed and began its read"
    );
    let r = w.read_io(1, v, 0).unwrap();
    ipc::with_pager(w.env.reg(), w.pagers[1].obj, |p| {
        p.area.as_deref_mut().unwrap().mark_sent(r)
    })
    .unwrap();
    w.answer(1, r).unwrap();
    assert_eq!(reader.result().map(|r| r.is_ok()), Some(true));
}

#[test]
fn a_destroyed_vmos_waiter_ends_at_its_areas_next_event() {
    let _g = ONE_AT_A_TIME.lock().unwrap_or_else(|e| e.into_inner());
    let mut w = world(1);
    let v = w.vmo(4);
    let i = w.stage(0, v, 0);
    w.answer(0, i).unwrap();
    // (S4) a write of another VMO's page is in flight, the machine has no frame: the reader waits
    let v2 = w.vmo(2);
    let wi = w.stage(0, v2, 0);
    w.exhaust();
    let node = w.read(0, v, 0, 90);
    assert_eq!(node.result(), None);
    // the reader's VMO is destroyed: nothing ends its wait at once; the area's next event does
    w.vmos.release(&mut w.mm, &mut w.jobs, v.id).unwrap();
    assert_eq!(node.result(), None, "no event of its own yet");
    w.answer(0, wi).unwrap();
    assert_eq!(
        node.result().map(|r| r.is_ok()),
        Some(true),
        "the answer's flush found the VMO gone: the waiter looks again"
    );
    assert_eq!(w.waiters(0), 0);
}

/// T389: a wait for a run of pages out on swap (a supply's source) has the reads of the run's other pages begun with the first, as far as the window goes (2 pages
/// here), so the call does not wait for them one at a time; a page of the run that is not out on swap is passed over.
#[test]
fn a_wait_for_a_run_begins_the_reads_of_the_run_as_far_as_the_window_goes() {
    let _g = ONE_AT_A_TIME.lock().unwrap_or_else(|e| e.into_inner());
    let mut w = world(1);
    let v = w.vmo(6);
    // pages 0, 2, 3 and 4 are out on the area; 1 and 5 are resident
    for page in [0, 2, 3, 4] {
        let i = w.stage(0, v, page);
        w.answer(0, i).unwrap();
    }
    let node = w.read_run(0, v, 0, 12, 6);
    assert_eq!(node.result(), None);
    assert!(w.read_io(0, v, 0).is_some(), "the page waited for");
    assert!(
        w.read_io(0, v, 1).is_none(),
        "a resident page is passed over"
    );
    assert!(
        w.read_io(0, v, 2).is_some(),
        "the next page out on swap: read ahead"
    );
    assert!(
        w.read_io(0, v, 3).is_none(),
        "the window (2 pages) is full: the rest is asked for when the call goes on"
    );
    // a wait for one page reads ahead of nothing
    let w2 = w.read_run(0, v, 4, 13, 1);
    assert_eq!(w2.result(), None);
    assert!(w.read_io(0, v, 3).is_none());
    // (the swap pager answers every read: the waiters end Ok)
    for page in [0, 2, 4] {
        let r = w.read_io(0, v, page).expect("its read begun");
        ipc::with_pager(w.env.reg(), w.pagers[0].obj, |p| {
            p.area.as_deref_mut().unwrap().mark_sent(r)
        })
        .unwrap();
        w.answer(0, r).unwrap();
    }
    assert_eq!(node.result().map(|r| r.is_ok()), Some(true));
    assert_eq!(w2.result().map(|r| r.is_ok()), Some(true));
    assert_eq!(w.waiters(0), 0);
}

/// T389: the read-ahead is never taken from a machine that is short of frames (the pages it reads sit in a marked source and no thread waits for them): with fewer free
/// frames than its floor only the waiter's own read begins.
#[test]
fn the_read_ahead_leaves_a_short_machine_alone() {
    let _g = ONE_AT_A_TIME.lock().unwrap_or_else(|e| e.into_inner());
    let mut w = world(1);
    let v = w.vmo(6);
    for page in [0, 1, 2] {
        let i = w.stage(0, v, page);
        w.answer(0, i).unwrap();
    }
    w.exhaust();
    for _ in 0..5 {
        w.free_one_frame();
    }
    let node = w.read_run(0, v, 0, 12, 4);
    assert!(w.read_io(0, v, 0).is_some(), "the waiter's own read begins");
    assert!(
        w.read_io(0, v, 1).is_none(),
        "no read ahead with 4 free frames"
    );
    {
        let r = w.read_io(0, v, 0).expect("its read begun");
        ipc::with_pager(w.env.reg(), w.pagers[0].obj, |p| {
            p.area.as_deref_mut().unwrap().mark_sent(r)
        })
        .unwrap();
        w.answer(0, r).unwrap();
    }
    assert_eq!(node.result().map(|r| r.is_ok()), Some(true));
    assert_eq!(w.waiters(0), 0);
}
