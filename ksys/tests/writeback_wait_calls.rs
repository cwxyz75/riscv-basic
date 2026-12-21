//! STR6: a writer's wait for write-back on the host (KERNEL-V1-SPEC amendment of 2026-12-20, item 6): `writeback_wait_begin` over a file VMO a pager made, with the request the node carries
//! (`WRITEBACK_KEY`, once per VMO, the first dirty run, written by the flush and **not lost when the pages were written meanwhile**), the end of the waits by `pager_fail_writeback` (the status),
//! by the pager's death (PEER_CLOSED) and by the VMO's end, and the look under the pager's lock that says a VMO with nothing dirty or in transit has nothing to wait for.
//!
//! Mutation check: key the wait by `GRANT_KEY` (or by page 0) and `a_wait_for_write_back_is_its_own_key...` fails (the request is the grant's, or a read's).
use abi::rights::Rights;
use abi::status::Status;
use abi::Handle;
use kcore::aspace::{AddressSpace, FileAt, PagerNeed, Put, Vmos};
use kcore::frame::FrameDb;
use kcore::ipc;
use kcore::job::{JobId, Jobs, Limits};
use kcore::object::ObjId;
use kcore::pager::{writeback_key, WaitNode};
use kcore::pagetable::PageTable;
use kcore::Mm;
use ksys::pager::*;
use ksys::{Process, UserState};

mod common;
use common::FakeMem;

const PAGE: u64 = 4096;
const KEY: u64 = 0x51;
const WRITEBACK: u64 = abi::pager::WRITEBACK;

struct W {
    mm: Mm<FakeMem>,
    vmos: Vmos,
    jobs: Jobs,
    us: UserState,
    pager: u64,
    chan: u64,
    pobj: ObjId,
    env: HostEnv,
    nodes: Vec<(u64, Box<WaitNode>)>,
    /// The server's job and the writer's.
    who: [JobId; 2],
    id: u64,
}

impl Drop for W {
    fn drop(&mut self) {
        for (_, n) in std::mem::take(&mut self.nodes) {
            if n.is_linked() {
                let _ = pager_wait_leave(&self.env, self.pobj, &n);
            }
        }
    }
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

/// A world with a pager, a file VMO of its (`WRITER_PAYS`, content one page, charged to the server's job) with page 0 supplied (clean), and a writer's job.
fn world() -> W {
    let mut mm = Mm {
        db: FrameDb::new(3000, 400),
        mem: FakeMem::default(),
    };
    let kernel = PageTable::new(&mut mm).unwrap();
    let mut us = UserState::new();
    ksys::put_process(&us.shared.procs, 1, new_process(&mut mm, &kernel, 1));
    let mut jobs = Jobs::new();
    let (pager, chan) = pager_create(&mut us, &mut jobs, 1, [0; 6]).unwrap();
    let (pid, pobj) = {
        let p = us.shared.procs.get(&1).unwrap();
        ipc::pager_ref_of(&us.shared.reg, &p.handles, Handle(pager), Rights::NONE).unwrap()
    };
    let env = HostEnv::new(&us, &jobs);
    let who = [
        jobs.create(JobId::ROOT, Limits::UNLIMITED).unwrap(),
        jobs.create(JobId::ROOT, Limits::UNLIMITED).unwrap(),
    ];
    let mut vmos = Vmos::new();
    vmos.reserve_one().unwrap();
    let uid = vmos.host_uids(1);
    let v = vmos
        .create_pager_file_in(&mut jobs, who[0], (pid, Some(pobj)), KEY, (PAGE, 1), uid, 0)
        .unwrap();
    assert!(vmos.set_writer_pays(v.id));
    let src = vmos.create(&mut jobs, 1).id;
    vmos.write(&mut mm, &mut jobs, src, 0, &[0x22u8; PAGE as usize])
        .unwrap();
    assert_eq!(vmos.supply(&mut mm, &mut jobs, v.id, 0, 1, src, 0), Ok(1));
    W {
        mm,
        vmos,
        jobs,
        us,
        pager,
        chan,
        pobj,
        env,
        nodes: Vec::new(),
        who,
        id: v.id,
    }
}

impl W {
    fn vmo_handle(&mut self) -> u64 {
        let vr = self.vmos.vr(self.id);
        let p = self.us.shared.procs.get(&1).unwrap();
        ipc::vmo_object_create_with(
            &mut kcore::ipc::Kobjs::new(&self.us.shared.reg, &mut self.us.sec),
            p.handles.held_mut(),
            vr,
            Rights::VMO,
            &mut kcore::ipc::Quota::new(&mut self.jobs, kcore::job::Payer::unpoliced(JobId::ROOT)),
        )
        .unwrap()
        .0
    }

    /// The writer's job writes a byte of page 0: the page is dirty and the writer pays for it.
    fn dirty(&mut self) {
        let mut at = FileAt::NEW;
        at.set_actor(self.who[1]);
        let data = [9u8; 1];
        self.vmos
            .file_write_step(
                &mut self.mm,
                &mut self.jobs,
                self.id,
                Put {
                    off: Some(0),
                    data: &data,
                    now: 3,
                    more: 0,
                },
                &mut at,
            )
            .unwrap();
        assert_eq!(self.jobs.dirty_paid(self.who[1]), 1);
    }

    /// The pager writes the page back: begin, done and the repay, as the calls do.
    fn written_back(&mut self) {
        self.vmos.writeback_begin(self.id, 0, 1).unwrap();
        assert_eq!(self.vmos.writeback_done(self.id, 0, 1).unwrap(), 1);
        self.vmos
            .writeback_repay(&mut self.jobs, self.id, 0, 1)
            .unwrap();
    }

    /// A writer's wait for write-back as `pager_wait_writeback` begins it, then the flush: `Linked`, or what else `writeback_wait_begin` said.
    fn wait(&mut self, tid: u64) -> Begin {
        let vmo = self.vmos.vr(self.id);
        let mut mem = kcore::vmofam::Single::new(&mut self.mm, &mut self.vmos, &mut self.jobs);
        let (pager, obj) = writeback_object(&mut mem, vmo).unwrap();
        let need = PagerNeed {
            pager,
            vmo,
            page: writeback_key(tid),
            pages: 1,
        };
        let mut node = Box::new(WaitNode::new(tid, vmo, writeback_key(tid)));
        node.set_run(1);
        let b = writeback_wait_begin(&self.env, &mut mem, &node, need, obj);
        if b == Begin::Linked {
            pager_flush(&mut self.env, &mut mem, obj);
            drop(mem);
            self.nodes.push((tid, node));
        }
        b
    }

    fn fail(&mut self, status: Status, kind: u64) -> Result<(), Status> {
        let vh = self.vmo_handle();
        pager_fail(
            &mut self.us,
            &mut kcore::vmofam::Single::new(&mut self.mm, &mut self.vmos, &mut self.jobs),
            &mut self.env,
            1,
            [self.pager, vh, 0, PAGE, status.code() as i64 as u64, kind],
        )
    }

    fn result_of(&self, tid: u64) -> Option<kcore::pager::Outcome> {
        self.nodes
            .iter()
            .find(|(t, _)| *t == tid)
            .and_then(|(_, n)| n.result())
    }

    fn requests(&mut self) -> Vec<[u64; 5]> {
        let p = self.us.shared.procs.get(&1).unwrap();
        let mut out = vec![];
        while let Ok(r) = ipc::channel_read_in(
            &mut kcore::ipc::Kobjs::new(&self.us.shared.reg, &mut self.us.sec),
            p.handles.held_mut(),
            Handle(self.chan),
            64,
            0,
            &mut self.jobs,
        ) {
            let w: Vec<u64> = r
                .data
                .chunks(8)
                .map(|c| u64::from_le_bytes(c.try_into().unwrap()))
                .collect();
            out.push(w.try_into().unwrap());
        }
        out
    }
}

/// Each waiter carries a request of its own, for the VMO's first dirty run (its key is its thread's `writeback_key`, a page's or a grant's is not): none depends on another waiter staying.
#[test]
fn a_wait_for_write_back_is_its_own_key_and_each_waiter_sends_its_request() {
    let mut w = world();
    w.dirty();
    // (the write's own dirty notice is a hint written by the memory worker, not by this flush)
    assert_eq!(w.wait(10), Begin::Linked);
    assert_eq!(w.requests(), vec![[KEY, 0, PAGE, WRITEBACK, 0]]);
    assert_eq!(w.wait(11), Begin::Linked);
    assert_eq!(
        w.requests(),
        vec![[KEY, 0, PAGE, WRITEBACK, 0]],
        "a request of its own"
    );
    assert_eq!(w.result_of(10), None);
}

/// A VMO with nothing dirty and nothing in transit has nothing to write back: no wait is begun, no request sent.
#[test]
fn a_clean_file_has_nothing_to_wait_for() {
    let mut w = world();
    assert_eq!(w.wait(10), Begin::Present);
    assert_eq!(w.requests(), Vec::<[u64; 5]>::new());
    // (a page in transit is on its way back: the wait is begun, and its flush has nothing to ask)
    w.dirty();
    w.vmos.writeback_begin(w.id, 0, 1).unwrap();
    assert_eq!(w.wait(11), Begin::Linked);
    assert_eq!(
        w.requests(),
        Vec::<[u64; 5]>::new(),
        "in transit: the pager is writing it already"
    );
}

/// The pages were written back between the link and the flush: the request is dropped as if written (nothing to ask), and the wait stays linked for the credits that ended it.
#[test]
fn a_request_for_pages_written_meanwhile_is_dropped() {
    let mut w = world();
    w.dirty();
    let vmo = w.vmos.vr(w.id);
    let mut mem = kcore::vmofam::Single::new(&mut w.mm, &mut w.vmos, &mut w.jobs);
    let (pager, obj) = writeback_object(&mut mem, vmo).unwrap();
    let need = PagerNeed {
        pager,
        vmo,
        page: writeback_key(10),
        pages: 1,
    };
    let mut node = Box::new(WaitNode::new(10, vmo, writeback_key(10)));
    node.set_run(1);
    assert_eq!(
        writeback_wait_begin(&w.env, &mut mem, &node, need, obj),
        Begin::Linked
    );
    drop(mem);
    w.nodes.push((10, node));
    w.written_back();
    let mut mem = kcore::vmofam::Single::new(&mut w.mm, &mut w.vmos, &mut w.jobs);
    pager_flush(&mut w.env, &mut mem, obj);
    drop(mem);
    assert_eq!(w.requests(), Vec::<[u64; 5]>::new());
}

/// `pager_fail` of kind WRITEBACK ends every wait of the VMO with the status; a failure of kind READ or GRANT does not touch them, and the pages stay dirty.
#[test]
fn a_permanent_failure_ends_the_waits_with_its_status() {
    let mut w = world();
    w.dirty();
    assert_eq!(w.wait(10), Begin::Linked);
    assert_eq!(w.wait(11), Begin::Linked);
    assert_eq!(
        w.fail(Status::BadState, abi::pager::READ),
        Ok(()),
        "a read failure"
    );
    assert_eq!(
        w.fail(Status::BadState, abi::pager::GRANT),
        Err(Status::InvalidArgs)
    );
    assert_eq!((w.result_of(10), w.result_of(11)), (None, None));
    assert_eq!(w.fail(Status::BadState, WRITEBACK), Ok(()));
    assert_eq!(w.result_of(10), Some(Err(Status::BadState)));
    assert_eq!(w.result_of(11), Some(Err(Status::BadState)));
    assert_eq!(
        w.jobs.dirty_paid(w.who[1]),
        1,
        "the page is still dirty and the writer's"
    );
    assert_eq!(w.fail(Status::Ok, WRITEBACK), Err(Status::InvalidArgs));
}

/// The pager's death ends the waits PEER_CLOSED and a later wait is refused; the count of the writer's pages stays (the pages are dirty still).
#[test]
fn the_death_of_the_pager_ends_the_waits() {
    let mut w = world();
    w.dirty();
    assert_eq!(w.wait(10), Begin::Linked);
    {
        let mut mem = kcore::vmofam::Single::new(&mut w.mm, &mut w.vmos, &mut w.jobs);
        pager_died(&mut w.env, &mut mem, w.pobj);
    }
    assert_eq!(w.result_of(10), Some(Err(Status::PeerClosed)));
    assert_eq!(w.wait(11), Begin::Failed(Status::PeerClosed));
    assert_eq!(w.jobs.dirty_paid(w.who[1]), 1);
    assert_eq!(
        pager_leftovers(&mut w.env).0,
        0,
        "an ended wait has left the index"
    );
}

/// A pager cannot fail a write-back with PEER_CLOSED or BAD_HANDLE: a writer reads those as a pager's death and a VMO's end. Nothing is ended.
#[test]
fn a_failure_cannot_say_a_death() {
    let mut w = world();
    w.dirty();
    assert_eq!(w.wait(10), Begin::Linked);
    for s in [Status::PeerClosed, Status::BadHandle] {
        assert_eq!(
            w.fail(s, abi::pager::WRITEBACK),
            Err(Status::InvalidArgs),
            "{s:?}"
        );
    }
    assert_eq!(w.result_of(10), None);
}

/// STR6 re-review F2: a `pager_writeback_done` that cleaned pages **ends the requests of the waiters** of the VMO with OK (each looks again, and asks again for the pages still dirty), so that a
/// waiter whose request was answered by a write-back that gave its job no room never sleeps with nothing outstanding. A done that cleaned nothing is no ending (the kernel's call ends the waits
/// only for `n > 0`), and the ending names the waits' keys and no read's or grant's.
///
/// Mutation check: make `writeback_waits_of` end `GRANT_KEY..` (or nothing) and the results stay `None`.
#[test]
fn a_write_back_done_ends_the_requests_of_the_waiters() {
    let mut w = world();
    w.dirty();
    assert_eq!(w.wait(10), Begin::Linked);
    assert_eq!(w.wait(11), Begin::Linked);
    let vh = w.vmo_handle();
    w.vmos.writeback_begin(w.id, 0, 1).unwrap();
    let (cleaned, _, e) = {
        let mut mem = kcore::vmofam::Single::new(&mut w.mm, &mut w.vmos, &mut w.jobs);
        pager_writeback_done_end(
            Caller::of(&w.us, 1).unwrap(),
            &mut mem,
            [w.pager, vh, 0, PAGE, 0, 0],
        )
        .unwrap()
    };
    assert_eq!(cleaned, 1);
    assert_eq!(
        (e.first, e.end),
        (kcore::pager::WRITEBACK_KEY, kcore::pager::GRANT_KEY)
    );
    assert_eq!((w.result_of(10), w.result_of(11)), (None, None));
    end_waits(&mut w.env, &e);
    assert_eq!(w.result_of(10), Some(Ok(())));
    assert_eq!(w.result_of(11), Some(Ok(())));
}

/// STR6 third re-review F2 (early QUOTA): a VMO that **ends before the writer asks** (a big one still draining, or a small one freed with its credit left to the memory worker) is *gone*, not a
/// dead pager: the wait is refused BAD_HANDLE, which the kernel reads as "the VMO's end credits what I paid for: sleep for that credit", and not PEER_CLOSED (which set the VMO aside and, with
/// none left, answered QUOTA though the credit was certain). The pager's death is still PEER_CLOSED.
///
/// Mutation check: map a gone VMO to `PeerClosed` in `writeback_object` or `writeback_wait_begin`: the assertions fail.
#[test]
fn a_vmo_that_has_ended_is_bad_handle_not_peer_closed() {
    let mut w = world();
    w.dirty();
    let vmo = w.vmos.vr(w.id);
    let (pager, obj) = {
        let mut mem = kcore::vmofam::Single::new(&mut w.mm, &mut w.vmos, &mut w.jobs);
        writeback_object(&mut mem, vmo).unwrap()
    };
    w.vmos.release(&mut w.mm, &mut w.jobs, w.id).unwrap();
    // (the VMO is released: its pages are credited by its drain)
    let mut mem = kcore::vmofam::Single::new(&mut w.mm, &mut w.vmos, &mut w.jobs);
    assert_eq!(
        writeback_object(&mut mem, vmo).err(),
        Some(Status::BadHandle),
        "gone, not a dead pager"
    );
    let need = PagerNeed {
        pager,
        vmo,
        page: writeback_key(10),
        pages: 1,
    };
    let node = Box::new(WaitNode::new(10, vmo, writeback_key(10)));
    assert_eq!(
        writeback_wait_begin(&w.env, &mut mem, &node, need, obj),
        Begin::Failed(Status::BadHandle)
    );
}
