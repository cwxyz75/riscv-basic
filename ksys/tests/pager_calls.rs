//! Pager calls on the host (MM9): the channel and the requests on it (once per page), supply moving frames and waking the waiters, failure,
//! and a destroyed pager failing every wait.
use abi::rights::Rights;
use abi::status::Status;
use abi::Handle;
use kcore::aspace::{AddressSpace, PagerNeed, Vmos};
use kcore::frame::FrameDb;
use kcore::hview::Lookup;
use kcore::ipc::{self, Quota};
use kcore::job::{JobId, Jobs, Limits};
use kcore::object::ObjId;
use kcore::pager::{Outcome, WaitNode};
use kcore::pagetable::PageTable;
use kcore::Mm;
use ksys::pager::*;
use ksys::{Machine, Process, UserState};
use std::collections::BTreeMap;

mod common;
use common::FakeMem;

#[derive(Default)]
struct Tlb {
    /// The sets the shootdowns were asked for, in order.
    asked: Vec<u64>,
}
impl Machine for Tlb {
    fn shootdown_batch(
        &mut self,
        cell: &klock::aslock::AsCell,
        _batch: &kcore::unmapbatch::UnmapBatch,
        _remote: bool,
    ) -> usize {
        let harts = cell.ran_on().targets_after_change();
        self.asked.push(harts.word(0));
        harts.count()
    }
}

struct W {
    mm: Mm<FakeMem>,
    vmos: Vmos,
    jobs: Jobs,
    us: UserState,
    pager: u64,
    chan: u64,
    tlb: Tlb,
    /// The pager's number and object (OMM1: the number is the next of a counter every test shares).
    pid: u64,
    pobj: ObjId,
    env: HostEnv,
    /// The waiters' nodes, by thread (each kept until its wait ended or was cancelled: the list's contract).
    nodes: BTreeMap<u64, Box<WaitNode>>,
}

impl Drop for W {
    /// Every node still linked leaves its list before it goes (a node freed while linked stops the test).
    fn drop(&mut self) {
        for (_, n) in std::mem::take(&mut self.nodes) {
            if n.is_linked() {
                let _ = pager_wait_leave(&self.env, self.pobj, &n);
            }
        }
    }
}

/// The pager (number and object) behind handle `h` of process 1.
fn pager_ref(us: &UserState, h: u64) -> (u64, ObjId) {
    let p = us.shared.procs.get(&1).unwrap();
    ipc::pager_ref_of(&us.shared.reg, &p.handles, Handle(h), Rights::NONE).unwrap()
}

/// A running process `pid` with an empty address space.
fn new_process(mm: &mut Mm<FakeMem>, kernel: &PageTable, pid: u64) -> Process {
    let mut space = AddressSpace::new(PageTable::new_with_kernel_half(mm, kernel).unwrap());
    space.set_owner_fresh(pid); // (the lists of mappings name processes: the walks find a space by its owner, T335)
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
    let (pid, pobj) = pager_ref(&us, pager);
    let env = HostEnv::new(&us, &jobs);
    W {
        mm,
        vmos: Vmos::new(),
        jobs,
        us,
        pager,
        chan,
        tlb: Tlb::default(),
        pid,
        pobj,
        env,
        nodes: BTreeMap::new(),
    }
}

impl W {
    /// Close process 1's handle `pager` to a pager object, its last, and do what the kernel does with the objects that destruction leaves (`bury`): each
    /// destroyed pager's body (its id and its request channel's kernel end, OSP5 item 4) goes to `pager_destroyed`. Returns the bodies' ids and ends.
    fn destroy_pager(&mut self, pager: u64) -> Vec<(u64, Handle)> {
        let p = self.us.shared.procs.get(&1).unwrap();
        p.handles
            .held_mut()
            .close(
                &mut kcore::ipc::Kobjs::new(&self.us.shared.reg, &mut self.us.sec),
                Handle(pager),
            )
            .unwrap();
        self.bury()
    }

    /// What the kernel does with the objects a destruction left: each destroyed pager's body goes to `pager_destroyed`.
    fn bury(&mut self) -> Vec<(u64, Handle)> {
        let mut bodies = Vec::new();
        for obj in self.us.objs().take_cleanups() {
            if let ipc::KObj::Pager(b) = obj {
                bodies.push(b);
            }
        }
        let mut out = Vec::new();
        for mut b in bodies {
            out.push((b.id, b.end));
            pager_destroyed(
                &mut self.env,
                &mut kcore::vmofam::Single::new(&mut self.mm, &mut self.vmos, &mut self.jobs),
                &mut b,
            );
        }
        out
    }

    /// The thread's wait ends (it took its result) or is cancelled: `None` for a cancel.
    fn end(&mut self, tid: u64) -> Option<Outcome> {
        let n = self.nodes.remove(&tid)?;
        match pager_wait_leave(&self.env, self.pobj, &n) {
            Leave::Ended(o) => Some(o),
            Leave::Cancelled => None,
            Leave::Gone => n.result(),
        }
    }

    /// Has the thread's wait a result?
    fn done(&self, tid: u64) -> bool {
        self.nodes.get(&tid).is_some_and(|n| n.result().is_some())
    }

    /// Is the thread linked and waiting?
    fn waiting(&self, tid: u64) -> bool {
        self.nodes.get(&tid).is_some_and(|n| n.is_linked())
    }

    /// Waiters linked to every pager of the world.
    fn waits(&mut self) -> usize {
        pager_leftovers(&mut self.env).0
    }

    /// The distinct pages the pager's waiters ask for.
    fn pending(&self) -> usize {
        let env = &self.env;
        ipc::with_pager(&env.reg, self.pobj, |p| {
            let mut n = 0;
            env.list(&mut p.waiters, &mut |l| n = kcore::pager::pending_pages(l));
            n
        })
        .unwrap_or(0)
    }

    /// Has the pager a request not written?
    fn any_unsent(&self) -> bool {
        let env = &self.env;
        ipc::with_pager(&env.reg, self.pobj, |p| {
            let mut n = false;
            env.list(&mut p.waiters, &mut |l| n = kcore::pager::has_unsent(l));
            n
        })
        .unwrap_or(false)
    }

    /// Is the pager alive?
    fn alive(&self) -> bool {
        ipc::with_pager(&self.env.reg, self.pobj, |p| p.alive) == Some(true)
    }

    /// A VMO handle in process 1 for store id `id`.
    fn vmo_handle(&mut self, id: u64, rights: Rights) -> u64 {
        let vr_id = self.vmos.vr(id);
        let p = self.us.shared.procs.get(&1).unwrap();
        ipc::vmo_object_create_with(
            &mut kcore::ipc::Kobjs::new(&self.us.shared.reg, &mut self.us.sec),
            p.handles.held_mut(),
            vr_id,
            rights,
            &mut Quota::new(&mut self.jobs, kcore::job::Payer::unpoliced(JobId::ROOT)),
        )
        .unwrap()
        .0
    }
    /// A pager's VMO (a file VMO, STR22) with `pages` pages of content, **every page granted** (the server answered the grants a store would ask for), and a handle to it.
    fn pager_vmo(&mut self, key: u64, pages: u64) -> (u64, u64) {
        let (id, h) = self.file_pager_vmo(key, pages * 4096);
        self.grant(id, 0, pages);
        (id, h)
    }
    /// `pager_grant` of pages `first .. first + pages` of VMO `id`, step by step as the call does.
    fn grant(&mut self, id: u64, first: u64, pages: u64) {
        let (mut at, end) = (first, first + pages);
        while at < end {
            at += self
                .vmos
                .trap_grant(&mut self.jobs, id, self.pid, (at, end))
                .unwrap();
        }
    }
    /// A pager's VMO (a file VMO: STR3, STR22) with content size `content`, and a handle with its rights.
    fn file_pager_vmo(&mut self, key: u64, content: u64) -> (u64, u64) {
        let id = self
            .vmos
            .create_pager_file_in(
                &mut self.jobs,
                JobId::ROOT,
                (self.pid, Some(self.pobj)),
                key,
                (content, 42),
                self.vmos.host_uids(1),
                0,
            )
            .unwrap();
        (id.id, self.vmo_handle(id.id, Rights::PAGER_FILE))
    }
    /// An anonymous VMO of `pages` committed pages that hold `fill`.
    fn source(&mut self, pages: u64, fill: u8) -> (u64, u64) {
        let id = self.vmos.create(&mut self.jobs, pages).id;
        self.vmos
            .write(
                &mut self.mm,
                &mut self.jobs,
                id,
                0,
                &vec![fill; pages as usize * 4096],
            )
            .unwrap();
        (id, self.vmo_handle(id, Rights::VMO))
    }
    /// The threads whose wait the last step ended, in order of tid.
    fn woken(&mut self) -> Vec<u64> {
        self.env.take_woken()
    }
    /// A thread's wait as the kernel begins it: the node linked in the pager's hold, then the flush. `Err` when the pager is gone (or found dead by the
    /// flush's write: the wait ended at once).
    fn begin(&mut self, tid: u64, vmo: u64, page: u64) -> Result<(), Status> {
        self.begin_run(tid, vmo, page, 1)
    }
    /// [`W::begin`] for a call that needs `pages` pages from `page` (NR1): its request asks the pager for them all.
    fn begin_run(&mut self, tid: u64, vmo: u64, page: u64, pages: u32) -> Result<(), Status> {
        let need = PagerNeed {
            pager: u32::try_from(self.pid).unwrap(),
            vmo: self.vmos.vr(vmo),
            page,
            pages,
        };
        let vr_vmo = need.vmo;
        let mut mem = kcore::vmofam::Single::new(&mut self.mm, &mut self.vmos, &mut self.jobs);
        let obj = need_object(&mut mem, &need).ok_or(Status::PeerClosed)?;
        let mut node = Box::new(WaitNode::new(tid, vr_vmo, page));
        node.set_run(pages);
        match pager_wait_begin(&self.env, &mut mem, &node, need, obj) {
            Begin::Linked => {}
            Begin::Present => return Ok(()),
            Begin::Failed(s) => return Err(s),
            Begin::Closed => return Err(Status::BadState),
        }
        pager_flush(&mut self.env, &mut mem, obj);
        drop(mem);
        if let Some(Err(s)) = node.result() {
            return Err(s);
        }
        self.nodes.insert(tid, node);
        Ok(())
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
    fn supply(
        &mut self,
        vmo_h: u64,
        off: u64,
        len: u64,
        src_h: u64,
        soff: u64,
    ) -> Result<(), Status> {
        let a = [self.pager, vmo_h, off, len, src_h, soff];
        self.supply_raw(a)
    }
    /// `pager_supply` by process 1, every address space held (as the kernel does until T335 slice C).
    fn supply_raw(&mut self, a: [u64; 6]) -> Result<(), Status> {
        let mut every = ksys::Spaces::every(&self.us.shared.procs).unwrap();
        let (ending, r) = pager_supply(
            &mut self.us,
            &mut every,
            &mut kcore::vmofam::Single::new(&mut self.mm, &mut self.vmos, &mut self.jobs),
            &mut self.tlb,
            1,
            a,
        );
        drop(every);
        if let Some(e) = ending {
            end_waits(&mut self.env, &e);
        }
        r
    }
    /// `pager_query_dirty` by process 1, its own space held.
    fn query_dirty(&mut self, a: [u64; 6]) -> Result<(u64, u64), Status> {
        let mut own = ksys::Spaces::one(&self.us.shared.procs, 1);
        pager_query_dirty(
            &mut self.us,
            &mut own,
            &mut kcore::vmofam::Single::new(&mut self.mm, &mut self.vmos, &mut self.jobs),
            1,
            a,
        )
    }
    /// `pager_writeback_begin` by process 1, every address space held (as the kernel does until T335 slice C).
    fn writeback_begin(&mut self, a: [u64; 6]) -> Result<u64, Status> {
        let mut every = ksys::Spaces::every(&self.us.shared.procs).unwrap();
        pager_writeback_begin(
            &mut self.us,
            &mut every,
            &mut kcore::vmofam::Single::new(&mut self.mm, &mut self.vmos, &mut self.jobs),
            &mut self.tlb,
            1,
            a,
        )
    }
}

#[test]
fn a_page_is_asked_for_once_however_many_wait_and_a_supply_wakes_them_all() {
    let mut w = world();
    let (vmo, vh) = w.pager_vmo(0x77, 8);
    w.begin(10, vmo, 3).unwrap();
    w.begin(11, vmo, 3).unwrap();
    w.begin(12, vmo, 4).unwrap();
    assert_eq!(
        w.requests(),
        vec![
            [0x77, 3 * 4096, 4096, abi::pager::READ, 0],
            [0x77, 4 * 4096, 4096, abi::pager::READ, 0]
        ],
        "one request per page, in order, with the VMO's key"
    );
    let (_, sh) = w.source(2, 0x42);
    w.supply(vh, 3 * 4096, 2 * 4096, sh, 0).unwrap();
    assert_eq!(w.woken(), vec![10, 11, 12]);
    for t in [10, 11, 12] {
        assert!(w.done(t));
        assert_eq!(w.end(t), Some(Ok(())));
    }
    assert_eq!(w.waits(), 0);
    // the pages are in the VMO now
    let mut b = [0u8; 4];
    w.vmos.read(&mut w.mm, vmo, 3 * 4096 + 7, &mut b).unwrap();
    assert_eq!(b, [0x42; 4]);
}

#[test]
fn a_failure_wakes_the_waiters_with_the_status_and_asks_nothing_again_until_someone_waits() {
    let mut w = world();
    let (vmo, vh) = w.pager_vmo(1, 4);
    w.begin(10, vmo, 0).unwrap();
    let fail = |w: &mut W, st: i64| {
        pager_fail(
            &mut w.us,
            &mut kcore::vmofam::Single::new(&mut w.mm, &mut w.vmos, &mut w.jobs),
            &mut w.env,
            1,
            [w.pager, vh, 0, 4096, st as u64, 0],
        )
    };
    assert_eq!(
        fail(&mut w, 0),
        Err(Status::InvalidArgs),
        "OK is not a failure"
    );
    assert_eq!(fail(&mut w, -999), Err(Status::InvalidArgs));
    assert_eq!(fail(&mut w, Status::TimedOut.code() as i64), Ok(()));
    assert_eq!(w.woken(), vec![10]);
    assert_eq!(w.end(10), Some(Err(Status::TimedOut)));
    w.requests();
    w.begin(11, vmo, 0).unwrap();
    assert_eq!(w.requests().len(), 1, "a new wait asks again");
}

/// OSP5 item 4 (OD316), OMM1: the kernel's end of a pager's request channel is the pager object's own state, under its lock: a channel end in the kernel's
/// table whose peer is the user end the caller got (and its object, by which every write goes), handed over with the object's body when the object is
/// destroyed, which closes it; then the pager names no object, no end, and is listed under no job.
#[test]
fn a_pager_s_request_channel_end_is_its_object_s_and_goes_with_it() {
    let mut w = world();
    let obj = w.pobj;
    let p1 = w.us.shared.procs.get(&1).unwrap();
    assert_eq!(
        p1.handles.held_ref().get(Handle(w.pager)).unwrap().obj,
        obj,
        "the object the caller's handle names"
    );
    let end = ipc::pager_end(&w.us.shared.reg, obj).expect("the object keeps its end");
    let kobj =
        w.us.shared
            .ktable
            .get(end)
            .expect("a handle in the kernel's table")
            .obj;
    assert_eq!(
        ipc::with_pager(&w.us.shared.reg, obj, |p| p.end_obj),
        Some(kobj),
        "the end's object, read once at creation"
    );
    let user = p1.handles.held_ref().get(Handle(w.chan)).unwrap().obj;
    assert_eq!(
        kcore::ipc::Kobjs::new(&w.us.shared.reg, &mut w.us.sec)
            .with_obj(kobj, |o| kcore::object::Object::peer(o))
            .flatten(),
        Some(user),
        "the other end of the caller's channel"
    );
    assert_eq!(pager_leftovers(&mut w.env), (0, 1), "listed under its job");
    let pager = w.pager;
    let bodies = w.destroy_pager(pager);
    assert_eq!(bodies, vec![(w.pid, end)], "the body brings the end");
    assert!(w.us.shared.ktable.get(end).is_err(), "the end is closed");
    assert_eq!(ipc::pager_end(&w.us.shared.reg, obj), None);
    assert_eq!(pager_leftovers(&mut w.env), (0, 0), "unlisted");
}

#[test]
fn a_destroyed_pager_fails_every_wait_and_refuses_new_ones() {
    let mut w = world();
    let (vmo, _) = w.pager_vmo(1, 4);
    w.begin(10, vmo, 0).unwrap();
    w.begin(11, vmo, 1).unwrap();
    let pager = w.pager;
    assert_eq!(w.destroy_pager(pager).len(), 1, "the pager's object went");
    assert_eq!(w.woken(), vec![10, 11]);
    assert_eq!(w.end(10), Some(Err(Status::PeerClosed)));
    assert_eq!(w.end(11), Some(Err(Status::PeerClosed)));
    assert_eq!(w.begin(12, vmo, 0), Err(Status::PeerClosed));
    assert_eq!(w.waits(), 0);
}

/// How many pager requests (40 bytes each, and the overhead of the message's entries) the user end's queue holds at its default capacity (KLIM6: a capacity in
/// cost bytes, not a count).
fn requests_that_fit() -> u64 {
    (abi::limits::CHANNEL_CAPACITY_DEFAULT / kcore::ipc::message_cost(abi::pager::REQUEST_BYTES, 0))
        as u64
}

#[test]
fn a_closed_channel_fails_the_waiters_and_a_full_one_keeps_the_request_pending() {
    let mut w = world();
    let (vmo, _) = w.pager_vmo(1, 1024);
    // fill the channel: requests that do not fit stay pending, and the waiters stay registered
    for t in 0..(requests_that_fit() + 5) {
        w.begin(100 + t, vmo, t).unwrap();
    }
    assert!(w.any_unsent(), "the channel is full");
    let before = w.waits();
    assert_eq!(before as u64, requests_that_fit() + 5);
    // the pager reads some: a flush writes the rest
    let got = w.requests();
    assert!(!got.is_empty());
    pager_flush(
        &mut w.env,
        &mut kcore::vmofam::Single::new(&mut w.mm, &mut w.vmos, &mut w.jobs),
        w.pobj,
    );
    assert!(!w.any_unsent(), "the rest were written");
    assert!(w.woken().is_empty());
    // the pager closes its end of the channel: the next write fails everything
    let p = w.us.shared.procs.get(&1).unwrap();
    p.handles
        .held_mut()
        .close(
            &mut kcore::ipc::Kobjs::new(&w.us.shared.reg, &mut w.us.sec),
            Handle(w.chan),
        )
        .unwrap();
    assert_eq!(w.begin(1, vmo, 1000), Err(Status::PeerClosed));
    assert!(!w.alive());
    assert!(!w.woken().is_empty(), "the old waiters end with the pager");
}

/// OMM1 (owner answer 1, review M3/M4): a reader that went after the request was written is found off the call tail, by the payer of the close that destroyed the reader
/// (the pager was listed: `pagers_reap`); AVR6 deleted the waiter's 10 ms tick, which was the other way a death was found.
#[test]
fn a_channel_closed_after_the_request_was_sent_kills_the_pager_for_waiters_and_newcomers() {
    {
        let mut w = world();
        let (vmo, _) = w.pager_vmo(1, 4);
        w.begin(10, vmo, 0).unwrap();
        w.requests();
        assert!(!w.any_unsent(), "the request was written");
        let p = w.us.shared.procs.get(&1).unwrap();
        p.handles
            .held_mut()
            .close(
                &mut kcore::ipc::Kobjs::new(&w.us.shared.reg, &mut w.us.sec),
                Handle(w.chan),
            )
            .unwrap();
        let mut mem = kcore::vmofam::Single::new(&mut w.mm, &mut w.vmos, &mut w.jobs);
        assert!(pagers_reap(&mut w.env, &mut mem), "a death was listed");
        drop(mem);
        assert_eq!(w.woken(), vec![10], "the waiter fails");
        assert_eq!(w.end(10), Some(Err(Status::PeerClosed)));
        assert_eq!(w.begin(11, vmo, 0), Err(Status::PeerClosed));
    }
}

#[test]
fn a_cancelled_wait_takes_its_request_and_a_supplied_page_is_not_waited_for() {
    let mut w = world();
    let (vmo, vh) = w.pager_vmo(1, 4);
    w.begin(10, vmo, 0).unwrap();
    w.begin(11, vmo, 0).unwrap();
    assert_eq!(w.pending(), 1);
    assert_eq!(w.end(10), None);
    assert_eq!(w.pending(), 1, "another thread still waits");
    assert_eq!(w.end(11), None);
    assert_eq!(w.pending(), 0, "nobody waits: nothing stays pending");
    let (_, sh) = w.source(1, 3);
    w.supply(vh, 0, 4096, sh, 0).unwrap();
    assert_eq!(w.begin(12, vmo, 0), Ok(()));
    assert!(!w.waiting(12), "the page is there: nothing registered");
}

/// P6 (OMM1): a request not written (the channel was full) is carried by the oldest waiter of its page; when that waiter gives up it passes to the next one,
/// and the next flush writes it once.
#[test]
fn an_unsent_request_passes_to_the_next_waiter_and_is_written_once() {
    let mut w = world();
    let (vmo, _) = w.pager_vmo(1, 1024);
    let full = requests_that_fit();
    for t in 0..full {
        w.begin(200 + t, vmo, 1 + t).unwrap();
    }
    w.begin(10, vmo, 0).unwrap();
    w.begin(11, vmo, 0).unwrap();
    assert!(
        w.any_unsent(),
        "the channel was full: page 0's request waits"
    );
    assert_eq!(w.end(10), None, "its carrier gives up");
    assert!(w.any_unsent(), "the request passed to the other waiter");
    assert_eq!(w.requests().len() as u64, full);
    pager_flush(
        &mut w.env,
        &mut kcore::vmofam::Single::new(&mut w.mm, &mut w.vmos, &mut w.jobs),
        w.pobj,
    );
    assert_eq!(
        w.requests(),
        vec![[1, 0, 4096, abi::pager::READ, 0]],
        "written once"
    );
    assert!(!w.any_unsent());
}

#[test]
fn supply_checks_its_arguments_in_order() {
    let mut w = world();
    let (_, vh) = w.pager_vmo(1, 4);
    let (_, sh) = w.source(2, 1);
    let (_, plain) = w.source(1, 1);
    let s = |w: &mut W, p: u64, v: u64, off: u64, len: u64, src: u64, so: u64| {
        w.supply_raw([p, v, off, len, src, so]).map(|_| ())
    };
    let pg = w.pager;
    assert_eq!(s(&mut w, 0x999, vh, 0, 4096, sh, 0), Err(Status::BadHandle));
    assert_eq!(s(&mut w, vh, vh, 0, 4096, sh, 0), Err(Status::WrongType));
    assert_eq!(s(&mut w, pg, 0x999, 0, 4096, sh, 0), Err(Status::BadHandle));
    assert_eq!(s(&mut w, pg, vh, 1, 4096, sh, 0), Err(Status::InvalidArgs));
    assert_eq!(s(&mut w, pg, vh, 0, 0, sh, 0), Err(Status::InvalidArgs));
    assert_eq!(
        s(&mut w, pg, plain, 0, 4096, sh, 0),
        Err(Status::InvalidArgs),
        "not a pager's VMO"
    );
    // (STR22: the VMO's size is the largest, so "past its end" is past that; the file's end is the content size, past which a supply is not taken but is no error)
    let last = abi::user::TOP - 4096;
    assert_eq!(
        s(&mut w, pg, vh, last, 2 * 4096, sh, 0),
        Err(Status::InvalidArgs),
        "past its end"
    );
    // a source without WRITE
    let ro = {
        let p = w.us.shared.procs.get(&1).unwrap();
        p.handles
            .held_mut()
            .duplicate(
                &mut kcore::ipc::Kobjs::new(&w.us.shared.reg, &mut w.us.sec),
                Handle(sh),
                Rights::READ,
            )
            .unwrap()
            .0
    };
    assert_eq!(s(&mut w, pg, vh, 0, 4096, ro, 0), Err(Status::AccessDenied));
    // a source range beyond what is committed, and the good one
    assert_eq!(
        s(&mut w, pg, vh, 0, 3 * 4096, sh, 0),
        Err(Status::InvalidArgs)
    );
    assert_eq!(s(&mut w, pg, vh, 0, 2 * 4096, sh, 0), Ok(()));
}

/// T261 PR 3 (OD158 (1), TLB2): a supply takes the source's pages out of every address space that maps them, and the shootdown goes to the union of the
/// harts that ran the spaces that lost a translation: not to the harts of a space that does not map the pages, and not to none.
#[test]
fn a_supply_fences_the_harts_of_the_spaces_that_mapped_the_source() {
    use kcore::aspace::Access;
    use kcore::pagetable::Perms;
    let mut w = world();
    let kernel = PageTable::new(&mut w.mm).unwrap();
    for pid in [2, 3] {
        let p = new_process(&mut w.mm, &kernel, pid);
        ksys::put_process(&w.us.shared.procs, pid, p);
    }
    let (src, sh) = w.source(2, 7);
    let (_, vh) = w.pager_vmo(5, 4);
    let user_rw = Perms {
        user: true,
        ..Perms::RW
    };
    // process 1 and 2 map the source and touch it; process 3 does not. Each ran on its own harts.
    let vr_src = w.vmos.vr(src);
    for (pid, harts) in [(1u64, [1usize, 2]), (2, [3, 4]), (3, [5, 6])] {
        let p = w.us.shared.procs.get(&pid).unwrap();
        for h in harts {
            p.aspace.ran_on().note(h);
        }
        if pid != 3 {
            let a = p.aspace.held_mut();
            a.map_region(&mut w.vmos, 0x40_0000, 2, vr_src, 0, user_rw)
                .unwrap();
            a.handle_fault(&mut w.mm, &mut w.vmos, &mut w.jobs, 0x40_0000, Access::Read)
                .unwrap();
        }
    }
    w.supply(vh, 0, 2 * 4096, sh, 0).unwrap();
    assert_eq!(
        w.tlb.asked,
        vec![0b0000_0110, 0b0001_1000],
        "the harts of each of the two spaces that lost a translation (one flush per space, by its own ASIDs and pages), and not process 3's"
    );
    // the pages are gone from the source's mappings: a second supply (of what is left, nothing mapped) fences nobody
    let (_, sh2) = w.source(1, 8);
    w.tlb.asked.clear();
    w.supply(vh, 2 * 4096, 4096, sh2, 0).unwrap();
    assert!(
        w.tlb.asked.is_empty(),
        "no space mapped them: no shootdown at all, got {:?}",
        w.tlb.asked
    );
}

/// T317: the dirty calls. A store makes a page dirty and the pager is told once; `pager_query_dirty` writes the runs to the caller's buffer;
/// `pager_writeback_begin` write-protects every mapping and fences the harts of the spaces that held a dirty page (and only those); `done` makes the
/// pages clean; a cut of the file ends the waits for the pages it took.
#[test]
fn the_dirty_calls_tell_the_pager_list_the_runs_fence_the_harts_and_end_the_waits_of_a_cut() {
    use kcore::aspace::Access;
    use kcore::pagetable::Perms;
    let mut w = world();
    let kernel = PageTable::new(&mut w.mm).unwrap();
    let p2 = new_process(&mut w.mm, &kernel, 2);
    ksys::put_process(&w.us.shared.procs, 2, p2);
    let (src, sh) = w.source(4, 7);
    let _ = src;
    let (pv, vh) = w.pager_vmo(5, 4);
    w.supply(vh, 0, 4 * 4096, sh, 0).unwrap();
    let user_rw = Perms {
        user: true,
        ..Perms::RW
    };
    // process 1 maps the pager's VMO and stores to pages 1 and 2; process 2 maps it and only reads, after (a read of a dirty page maps it writable)
    let vr_pv = w.vmos.vr(pv);
    for (pid, harts) in [(1u64, [1usize, 2]), (2, [3, 4])] {
        let p = w.us.shared.procs.get(&pid).unwrap();
        for h in harts {
            p.aspace.ran_on().note(h);
        }
        let a = p.aspace.held_mut();
        a.map_region(&mut w.vmos, 0x50_0000, 4, vr_pv, 0, user_rw)
            .unwrap();
        for page in 0..4u64 {
            let write = pid == 1 && (page == 1 || page == 2);
            let access = if write { Access::Write } else { Access::Read };
            a.handle_fault(
                &mut w.mm,
                &mut w.vmos,
                &mut w.jobs,
                0x50_0000 + page * 4096,
                access,
            )
            .unwrap();
        }
    }
    // the caller's buffer for the query: a page of its own
    let buf = w.vmos.create(&mut w.jobs, 1).id;
    let vr_buf = w.vmos.vr(buf);
    {
        let a = w.us.shared.procs.get(&1).unwrap().aspace.held_mut();
        a.map_region(&mut w.vmos, 0x40_0000, 1, vr_buf, 0, user_rw)
            .unwrap();
        a.handle_fault(
            &mut w.mm,
            &mut w.vmos,
            &mut w.jobs,
            0x40_0000,
            Access::Write,
        )
        .unwrap();
    }
    // the pager is told once, when the first page went dirty: the key, the first run, the kind WRITEBACK
    pager_send_notices(
        &mut w.env,
        &mut kcore::vmofam::Single::new(&mut w.mm, &mut w.vmos, &mut w.jobs),
    );
    assert_eq!(
        w.requests(),
        vec![[5, 4096, 8192, abi::pager::WRITEBACK, 0]],
        "one notice, for the run the store made"
    );
    pager_send_notices(
        &mut w.env,
        &mut kcore::vmofam::Single::new(&mut w.mm, &mut w.vmos, &mut w.jobs),
    );
    assert!(w.requests().is_empty(), "never twice");
    // the query: one run, in bytes, and `avail` says how many there are
    macro_rules! mem {
        ($w:ident) => {
            &mut kcore::vmofam::Single::new(&mut $w.mm, &mut $w.vmos, &mut $w.jobs)
        };
    }
    let r = w.query_dirty([w.pager, vh, 0, 4 * 4096, 0x40_0000, 8]);
    assert_eq!(r, Ok((1, 1)));
    let mut got = [0u8; 32];
    w.vmos.read(&mut w.mm, buf, 0, &mut got).unwrap();
    let words: Vec<u64> = got
        .chunks(8)
        .map(|c| u64::from_le_bytes(c.try_into().unwrap()))
        .collect();
    // (STR22: every pager's VMO is a file: the header first, the content size and the time of the last change, then the run)
    assert_eq!(words, vec![4 * 4096, 42, 4096, 8192]);
    // refused: a buffer that is not the caller's memory (nothing is changed), a VMO that is not this pager's range, an empty or unaligned range
    assert!(w
        .query_dirty([w.pager, vh, 0, 4 * 4096, 0x7000_0000, 8])
        .is_err());
    assert_eq!(
        w.query_dirty([w.pager, vh, 1, 4096, 0x40_0000, 8]),
        Err(Status::InvalidArgs)
    );
    assert_eq!(
        pager_writeback_done(&mut w.us, mem!(w), 1, [w.pager, vh, 0, 0, 0, 0]),
        Err(Status::InvalidArgs)
    );
    assert_eq!(
        w.writeback_begin([w.pager, vh, abi::user::TOP - 4096, 2 * 4096, 0, 0]),
        Err(Status::InvalidArgs),
        "past the end of the VMO (its size is the largest, STR22)"
    );
    // begin: two pages go in transit; the harts of each space that held a writable translation of them are fenced, one flush for each
    w.tlb.asked.clear();
    let moved = w.writeback_begin([w.pager, vh, 0, 4 * 4096, 0, 0]);
    assert_eq!(moved, Ok(2));
    assert_eq!(w.tlb.asked, vec![0b0000_0110, 0b0001_1000]);
    // a begin with nothing dirty fences nobody
    w.tlb.asked.clear();
    let again = w.writeback_begin([w.pager, vh, 0, 4 * 4096, 0, 0]);
    assert_eq!(again, Ok(0));
    assert!(w.tlb.asked.is_empty());
    // a store in process 1 now faults (write was taken away) and makes page 1 dirty again; done cleans the other one only
    // (STR22: a page in transit that is stored to goes dirty again only with a new grant: the server answers it)
    w.grant(pv, 1, 1);
    w.us.shared
        .procs
        .get(&1)
        .unwrap()
        .aspace
        .held_mut()
        .handle_fault(
            &mut w.mm,
            &mut w.vmos,
            &mut w.jobs,
            0x50_0000 + 4096,
            Access::Write,
        )
        .unwrap();
    assert_eq!(
        pager_writeback_done(&mut w.us, mem!(w), 1, [w.pager, vh, 0, 4 * 4096, 0, 0]),
        Ok(1)
    );
    // a cut of the file to two pages: the thread waiting for page 3 (a pager's page that cannot be supplied now) ends, and finds the end of the file for itself
    let (id2, vh2) = w.pager_vmo(6, 4);
    w.begin(9, id2, 3).unwrap();
    assert_eq!(w.requests().len(), 1);
    {
        use kcore::aspace::FileAt;
        let mut at = FileAt::NEW;
        while !w
            .vmos
            .set_content_size_step(&mut w.mm, &mut w.jobs, id2, 2 * 4096, 7, &mut at)
            .unwrap()
        {}
        assert_eq!(at.cut_range(), Some((2, 4)));
        w.vmos
            .file_cut_run(&mut w.mm, &mut w.jobs, id2)
            .expect("the cut's drop of pages");
    }
    let vr2 = w.vmos.vr(id2);
    let e = pager_shrunk(mem!(w), vr2).expect("a pager's VMO");
    end_waits(&mut w.env, &e);
    assert_eq!(w.woken(), vec![9]);
    assert_eq!(
        w.end(9),
        Some(Ok(())),
        "the waiter looks again and finds the end"
    );
    let _ = vh2;
}

/// KW1 (AC7): the range calls of a pager work over their range in one section, so a range of more than `MAX_PAGER_RANGE_PAGES` pages is TOO_BIG, after
/// the range is known to be the pager's and inside the VMO (INVALID_ARGS first) and before anything else is looked at or changed; at the limit it is taken.
#[test]
fn the_range_calls_refuse_a_range_over_their_limit_before_any_effect() {
    let cap = abi::limits::MAX_PAGER_RANGE_PAGES;
    let mut w = world();
    let (vmo, vh) = w.pager_vmo(1, cap + 2);
    w.begin(10, vmo, 0).unwrap();
    let over = (cap + 1) * 4096;
    let pg = w.pager;
    macro_rules! mem {
        ($w:ident) => {
            &mut kcore::vmofam::Single::new(&mut $w.mm, &mut $w.vmos, &mut $w.jobs)
        };
    }
    // (the source handle is not looked at: a value that names nothing would be BAD_HANDLE after the range)
    assert_eq!(w.supply(vh, 0, over, 0x999, 0), Err(Status::TooBig));
    assert_eq!(
        pager_fail(
            &mut w.us,
            mem!(w),
            &mut w.env,
            1,
            [pg, vh, 0, over, Status::NoMemory.code() as i64 as u64, 0]
        ),
        Err(Status::TooBig)
    );
    assert!(w.woken().is_empty(), "the refused failure woke nobody");
    assert_eq!(
        w.query_dirty([pg, vh, 0, over, 0x7000_0000, 8]),
        Err(Status::TooBig),
        "before the buffer is looked at"
    );
    assert_eq!(
        w.writeback_begin([pg, vh, 0, over, 0, 0]),
        Err(Status::TooBig)
    );
    assert_eq!(
        pager_writeback_done(&mut w.us, mem!(w), 1, [pg, vh, 0, over, 0, 0]),
        Err(Status::TooBig)
    );
    // (past the VMO's end, the largest size, is INVALID_ARGS whatever the length)
    assert_eq!(
        pager_writeback_done(
            &mut w.us,
            mem!(w),
            1,
            [pg, vh, abi::user::TOP - 4096, (cap + 2) * 4096, 0, 0]
        ),
        Err(Status::InvalidArgs)
    );
    // at the limit: taken
    assert_eq!(
        pager_writeback_done(&mut w.us, mem!(w), 1, [pg, vh, 0, cap * 4096, 0, 0]),
        Ok(0)
    );
    assert_eq!(
        pager_fail(
            &mut w.us,
            mem!(w),
            &mut w.env,
            1,
            [
                pg,
                vh,
                0,
                cap * 4096,
                Status::NoMemory.code() as i64 as u64,
                0
            ]
        ),
        Ok(())
    );
    assert_eq!(
        w.woken(),
        vec![10],
        "the failure at the limit ended the wait"
    );
}

// ---- T335 slice C (ASC3): a supply's and a writeback's walk over the mappings, one space at a time, never two nested ----

impl W {
    /// A walk run as the kernel runs it: each next under the family's lock with no space held, each visit holding its owner's space alone (the
    /// section's held set checked), then (for all but a supply, whose end is its last section) the end. The owners visited, in order.
    fn run_walk(&mut self, mut walk: ksys::VmoWalk) -> Vec<u64> {
        let mut owners = Vec::new();
        loop {
            let v = ksys::walks::walk_next_visit(
                &mut kcore::vmofam::Single::new(&mut self.mm, &mut self.vmos, &mut self.jobs),
                &mut walk,
            );
            let Some(v) = v else { break };
            let mut one = ksys::Spaces::one(&self.us.shared.procs, v.owner);
            assert_eq!(
                one.pids(),
                vec![v.owner],
                "a visit holds its owner's space alone"
            );
            ksys::walks::walk_visit(
                (&self.us.shared.procs, &mut one),
                &mut kcore::vmofam::Single::new(&mut self.mm, &mut self.vmos, &mut self.jobs),
                &mut self.tlb,
                &walk,
                v,
            );
            owners.push(v.owner);
        }
        if walk.end != ksys::WalkEnd::Supply {
            ksys::walks::walk_end(
                &mut kcore::vmofam::Single::new(&mut self.mm, &mut self.vmos, &mut self.jobs),
                &walk,
            );
        }
        owners
    }
}

/// Three processes, each mapping `vmo`'s first `pages` pages at 0x40_0000 and touching the first (`write`: with a store).
fn mappers(w: &mut W, vmo: u64, pages: u64, write: bool) {
    use kcore::aspace::Access;
    use kcore::pagetable::Perms;
    let kernel = PageTable::new(&mut w.mm).unwrap();
    for pid in [2, 3] {
        if !w.us.procs.contains_key(&pid) {
            let p = new_process(&mut w.mm, &kernel, pid);
            ksys::put_process(&w.us.shared.procs, pid, p);
        }
    }
    let user_rw = Perms {
        user: true,
        ..Perms::RW
    };
    for pid in [1u64, 2, 3] {
        let a = w.us.shared.procs.get(&pid).unwrap().aspace.held_mut();
        let vr_34807 = w.vmos.vr(vmo);
        a.map_region(&mut w.vmos, 0x40_0000, pages, vr_34807, 0, user_rw)
            .unwrap();
        let access = if write { Access::Write } else { Access::Read };
        a.handle_fault(&mut w.mm, &mut w.vmos, &mut w.jobs, 0x40_0000, access)
            .unwrap();
    }
}

/// `pager_supply`: the first section holds no space; the source's three mappers lose its pages one space at a time; meanwhile a fault on the source is
/// held off and a decommit of it answers RETRY; the last section moves the frames.
#[test]
fn a_supply_holds_no_space_and_clears_the_sources_mappers_one_at_a_time() {
    use kcore::aspace::{Access, FaultError};
    let mut w = world();
    let (src, sh) = w.source(2, 7);
    let (pv, vh) = w.pager_vmo(5, 2);
    mappers(&mut w, src, 2, false);
    let mut call = SupplyCall::EMPTY;
    pager_supply_begin(
        ksys::pager::Caller::of(&w.us, 1).unwrap(),
        &mut kcore::vmofam::Single::new(&mut w.mm, &mut w.vmos, &mut w.jobs),
        [w.pager, vh, 0, 2 * 4096, sh, 0],
        &mut call,
    )
    .unwrap();
    // the fence: a fault on the source (any access) is held off, and a call that would change it answers RETRY
    // (through a mapping made now: the pages already mapped are the walk's to take away)
    let a = w.us.shared.procs.get(&2).unwrap().aspace.held_mut();
    let user_r = kcore::pagetable::Perms {
        user: true,
        ..kcore::pagetable::Perms::R
    };
    let vr_36234 = w.vmos.vr(src);
    a.map_region(&mut w.vmos, 0x60_0000, 2, vr_36234, 0, user_r)
        .unwrap();
    let r = a.handle_fault(&mut w.mm, &mut w.vmos, &mut w.jobs, 0x60_0000, Access::Read);
    assert_eq!(r, Err(FaultError::Fenced));
    assert!(w.vmos.decommit(&mut w.mm, &mut w.jobs, src, 0, 1).is_err());
    let owners = w.run_walk(call.walk);
    assert_eq!(
        owners,
        vec![1, 2, 3],
        "every mapper of the source, ascending"
    );
    let (ending, r) = pager_supply_finish(
        &mut kcore::vmofam::Single::new(&mut w.mm, &mut w.vmos, &mut w.jobs),
        &call,
    );
    r.unwrap();
    end_waits(&mut w.env, &ending);
    assert_eq!(w.vmos.committed_pages(src), Some(0), "the pages moved");
    assert_eq!(w.vmos.committed_pages(pv), Some(2));
    assert!(!w.vmos.is_walking(src), "the source's mark is down");
    for pid in [1, 2, 3] {
        assert!(
            w.us.procs[&pid]
                .aspace
                .held_ref()
                .table()
                .translate(&w.mm, 0x40_0000)
                .is_none(),
            "process {pid} still maps the source's page"
        );
    }
}

/// `pager_writeback_begin`: the first section holds no space; the write permission leaves the three mappers one space at a time; meanwhile
/// `pager_writeback_done` and another begin answer RETRY.
#[test]
fn a_writeback_begin_holds_no_space_and_protects_the_mappers_one_at_a_time() {
    let mut w = world();
    let (_, sh) = w.source(2, 7);
    let (pv, vh) = w.pager_vmo(5, 2);
    w.supply(vh, 0, 2 * 4096, sh, 0).unwrap();
    mappers(&mut w, pv, 2, true);
    let mut walk = ksys::VmoWalk::EMPTY;
    let moved = pager_writeback_start(
        ksys::pager::Caller::of(&w.us, 1).unwrap(),
        &mut kcore::vmofam::Single::new(&mut w.mm, &mut w.vmos, &mut w.jobs),
        [w.pager, vh, 0, 2 * 4096, 0, 0],
        &mut walk,
    )
    .unwrap();
    assert_eq!(moved, 1, "the stored page went in transit: a walk");
    assert_eq!(
        pager_writeback_done(
            &mut w.us,
            &mut kcore::vmofam::Single::new(&mut w.mm, &mut w.vmos, &mut w.jobs),
            1,
            [w.pager, vh, 0, 2 * 4096, 0, 0]
        ),
        Err(ksys::refuse()),
        "a done while the begin's walk runs"
    );
    // (the refusal posted its need: the walk's fence, which the kernel waits for before it makes the call again)
    assert_eq!(
        w.vmos.take_need().map(|n| n.pager),
        Some(kcore::aspace::FENCE_PAGER),
        "the done's refusal posted the fence"
    );
    assert_eq!(
        w.writeback_begin([w.pager, vh, 0, 2 * 4096, 0, 0]),
        Err(ksys::refuse())
    );
    assert_eq!(
        w.vmos.take_need().map(|n| n.pager),
        Some(kcore::aspace::FENCE_PAGER),
        "the begin's refusal posted the fence"
    );
    let owners = w.run_walk(walk);
    assert_eq!(owners, vec![1, 2, 3]);
    assert!(!w.vmos.is_walking(pv));
    for pid in [1, 2, 3] {
        let t = w.us.procs[&pid]
            .aspace
            .held_ref()
            .table()
            .translate(&w.mm, 0x40_0000);
        assert!(
            t.is_some_and(|t| !t.perms.write),
            "process {pid} still writes"
        );
    }
}

/// KSC4, ORG1, OMM1: the pagers whose request channel lost its reader are found when the registry's count of destroyed peers says some died: the close's
/// payer's reap (`pagers_reap`, AVR1) takes the stack of listed pagers. After every step of a random run of creating pagers, closing a channel's
/// user end, destroying a pager and running the walk, a live pager whose reader went is a death the count has not given up yet: it is never 0 while one is
/// alive; and a run of the walk leaves none alive.
#[test]
fn the_count_of_dead_pager_channels_misses_none_after_random_operations() {
    let mut w = world();
    let mut made = vec![(w.pager, w.chan, w.pobj)];
    let mut open = vec![true];
    let mut gone = vec![false];
    let mut seed = 0x9E37_79B9_7F4A_7C15_u64;
    let mut reaped = 0;
    let dead_alive = |w: &W, made: &[(u64, u64, ObjId)]| -> usize {
        made.iter()
            .filter(|&&(_, _, o)| {
                ipc::with_pager(&w.us.shared.reg, o, |p| {
                    p.alive && channel_closed(&w.us.shared.reg, p.end_obj)
                }) == Some(true)
            })
            .count()
    };
    for step in 0..600 {
        seed = seed
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        let pick = (seed >> 40) as usize;
        match (seed >> 33) % 5 {
            0 if made.len() < 28 => {
                let (h, c) = pager_create(&mut w.us, &mut w.jobs, 1, [0; 6]).unwrap();
                let (_, o) = pager_ref(&w.us, h);
                made.push((h, c, o));
                open.push(true);
                gone.push(false);
            }
            1 | 2 => {
                let i = pick % made.len();
                if open[i] {
                    let p = w.us.shared.procs.get(&1).unwrap();
                    p.handles
                        .held_mut()
                        .close(
                            &mut kcore::ipc::Kobjs::new(&w.us.shared.reg, &mut w.us.sec),
                            Handle(made[i].1),
                        )
                        .unwrap();
                    open[i] = false;
                }
            }
            3 => {
                let i = pick % made.len();
                if !gone[i] {
                    let b = w.destroy_pager(made[i].0);
                    assert_eq!(b.len(), 1, "step {step}: the pager's object went");
                    gone[i] = true;
                }
            }
            _ => {
                reaped += dead_alive(&w, &made);
                pagers_reap(
                    &mut w.env,
                    &mut kcore::vmofam::Single::new(&mut w.mm, &mut w.vmos, &mut w.jobs),
                );
                assert_eq!(
                    dead_alive(&w, &made),
                    0,
                    "step {step}: the walk found them all"
                );
            }
        }
        if dead_alive(&w, &made) != 0 {
            assert!(
                w.us.objs().shared().pager_dead_pending(),
                "step {step}: a dead channel and the stack says nothing"
            );
        }
    }
    assert!(reaped > 3, "the run reaped some pagers ({reaped})");
}

/// OSP4 part 2 (charge-then-publish): a pager's destruction may be handed a memory section left open (a swap area's death undoes its I/O in one, which keeps
/// the family, the ledger's gate and `FRAME`), and then takes objects (the kernel's end of the pager's channel). The section ends inside it, before them.
/// The negative control: an object taken with the section left open panics in the host's order oracle.
#[test]
fn a_dead_pager_s_section_ends_before_its_channel_is_closed() {
    use kcore::vmofam::MemAccess;
    let mut w = world();
    let (vmo, _) = w.pager_vmo(1, 4);
    w.begin(10, vmo, 0).unwrap();
    // (the kernel's end, read through the pager's object before any section: OSP5 item 4)
    let end = ipc::pager_end(&w.us.shared.reg, w.pobj).unwrap();
    let need = PagerNeed {
        pager: u32::try_from(w.pid).unwrap(),
        vmo: w.vmos.vr(vmo),
        page: 0,
        pages: 1,
    };
    {
        // (the control: a section that reached the family and the ledger, left open, makes the close of the kernel's end panic)
        let mut mem = kcore::vmofam::Single::new(&mut w.mm, &mut w.vmos, &mut w.jobs);
        let _ = mem.fam(need.vmo).vmos.still_needed(need);
        mem.jobs();
        let ksys::UserState { shared, sec, .. } = &mut w.us;
        let ksys::Shared { reg, ktable, .. } = &**shared;
        let objs = &mut kcore::ipc::Kobjs::new(reg, sec);
        let bad = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            ipc::channel_peer_closed(objs, ktable, end)
        }));
        assert!(bad.is_err(), "an object taken under an open section panics");
        mem.end();
    }
    // (the body the object's destruction hands over)
    let p = w.us.shared.procs.get(&1).unwrap();
    p.handles
        .held_mut()
        .close(
            &mut kcore::ipc::Kobjs::new(&w.us.shared.reg, &mut w.us.sec),
            Handle(w.pager),
        )
        .unwrap();
    let mut body =
        w.us.objs()
            .take_cleanups()
            .into_iter()
            .find_map(|o| match o {
                ipc::KObj::Pager(b) => Some(b),
                _ => None,
            })
            .unwrap();
    // (the same section left open by an earlier step: the destruction ends it before the channel goes)
    let mut mem = kcore::vmofam::Single::new(&mut w.mm, &mut w.vmos, &mut w.jobs);
    let _ = mem.fam(need.vmo).vmos.still_needed(need);
    mem.jobs();
    pager_destroyed(&mut w.env, &mut mem, &mut body);
    drop(mem);
    assert_eq!(w.woken(), vec![10]);
    assert!(
        w.us.shared.ktable.get(end).is_err(),
        "the kernel's end is closed"
    );
}

/// An env that counts the registry looks of a reap (each pager looked at, each batch of waiters ended, takes the registry through `reg`).
struct CountEnv<'a> {
    inner: &'a mut HostEnv,
    looks: std::cell::Cell<u64>,
}
impl Env for CountEnv<'_> {
    fn reg(&self) -> &kcore::object::Registry<ipc::KObj> {
        self.looks.set(self.looks.get() + 1);
        self.inner.reg()
    }
    fn list(
        &self,
        head: &mut kcore::pager::PagerIndex,
        f: &mut dyn FnMut(&mut klock::waitlist::WaitIndex<'_>),
    ) {
        self.inner.list(head, f)
    }
    fn write(&mut self, end: ObjId, msg: &[u8]) -> Result<(), Status> {
        self.inner.write(end, msg)
    }
    fn close_kernel_end(&mut self, h: Handle, job: kcore::job::JobId, c: kcore::ipc::PagerClose) {
        self.inner.close_kernel_end(h, job, c)
    }
    fn wake(&mut self, tids: &[u64]) {
        self.inner.wake(tids)
    }
    fn jobs(&mut self) -> &mut dyn kcore::job::JobsAt {
        self.inner.jobs()
    }
}

/// What the death of one pager's reader costs the payer, in registry looks, when `others` other pagers (live, readers open) exist, with `waiters` waiting on the
/// dead one. AVR1 (OD417, KW1): the close lists the pager, and the payer's reap looks at it and its waiters alone.
fn death_looks(others: usize, waiters: u64) -> (u64, u64) {
    let mut w = world();
    w.us.shared.reg.set_object_cap(8 * (others + 16));
    for _ in 0..others {
        pager_create(&mut w.us, &mut w.jobs, 1, [0; 6]).unwrap();
    }
    let (vmo, _) = w.pager_vmo(1, 4);
    for t in 0..waiters {
        w.begin(100 + t, vmo, t % 4).unwrap();
    }
    w.requests();
    let p = w.us.shared.procs.get(&1).unwrap();
    p.handles
        .held_mut()
        .close(
            &mut kcore::ipc::Kobjs::new(&w.us.shared.reg, &mut w.us.sec),
            Handle(w.chan),
        )
        .unwrap();
    assert!(
        w.us.objs().shared().pager_dead_pending(),
        "the close listed the pager"
    );
    let mut env = CountEnv {
        inner: &mut w.env,
        looks: std::cell::Cell::new(0),
    };
    let mut mem = kcore::vmofam::Single::new(&mut w.mm, &mut w.vmos, &mut w.jobs);
    assert!(pagers_reap(&mut env, &mut mem));
    let looks = env.looks.get();
    drop(mem);
    assert!(!w.alive(), "the pager is dead");
    assert_eq!(
        w.env.take_woken().len() as u64,
        waiters,
        "every waiter was ended and woken"
    );
    assert!(!w.us.objs().shared().pager_dead_pending());
    (looks, waiters)
}

/// AVR1 acceptance 6: the death's cost does not depend on the other pagers: one and 10,000 others, the same looks; and the waiters' ends are in batches of
/// `BATCH` (the cost grows with them alone). (Mutation, recorded in the PR: the reap finds the dead pager by walking every job's pagers: the count at 10,000 is
/// 10,000 more.)
#[test]
fn a_pagers_death_costs_its_own_waiters_not_the_other_pagers() {
    let (one, _) = death_looks(1, 3);
    let (many, _) = death_looks(10_000, 3);
    eprintln!("death looks: 1 other pager {one}, 10000 others {many}");
    assert_eq!(one, many, "looks with 1 and with 10,000 other pagers");
    assert!(one <= 40, "a bounded number of looks: {one}");
    // the waiters: 3 and 40 (three batches): the looks grow by the batches
    let (w40, _) = death_looks(1, 40);
    assert!(
        w40 <= one + 2 * 40 / 16 + 4,
        "{w40} looks for 40 waiters, {one} for 3"
    );
}

/// An env whose first wake looks at the pager: what `alive` was when the first waiters were ended (a wake is made after each batch, with no lock held).
struct AliveAtWake<'a> {
    inner: &'a mut HostEnv,
    pager: ObjId,
    seen: Option<bool>,
}
impl Env for AliveAtWake<'_> {
    fn reg(&self) -> &kcore::object::Registry<ipc::KObj> {
        self.inner.reg()
    }
    fn list(
        &self,
        head: &mut kcore::pager::PagerIndex,
        f: &mut dyn FnMut(&mut klock::waitlist::WaitIndex<'_>),
    ) {
        self.inner.list(head, f)
    }
    fn write(&mut self, end: ObjId, msg: &[u8]) -> Result<(), Status> {
        self.inner.write(end, msg)
    }
    fn close_kernel_end(&mut self, h: Handle, job: kcore::job::JobId, c: kcore::ipc::PagerClose) {
        self.inner.close_kernel_end(h, job, c)
    }
    fn wake(&mut self, tids: &[u64]) {
        if self.seen.is_none() {
            self.seen = ipc::with_pager(self.inner.reg(), self.pager, |p| p.alive);
        }
        self.inner.wake(tids)
    }
    fn jobs(&mut self) -> &mut dyn kcore::job::JobsAt {
        self.inner.jobs()
    }
}

/// AVR1 (OD417): a death clears `alive` **then** ends the waiters, so that a wait that begins between the two is refused at its begin (`pager_wait_begin` registers only
/// while `alive`, under the same `OBJ`) and none is left registered for good. Deterministic: the first batch of waiters is woken with `alive` already false.
/// (Mutation, recorded in the PR: `--features fault-pager-died-end-first` fails it.)
#[test]
fn a_death_clears_alive_before_it_ends_the_waiters() {
    let mut w = world();
    let (vmo, _) = w.pager_vmo(1, 4);
    for t in 0..3u64 {
        w.begin(100 + t, vmo, t).unwrap();
    }
    let pobj = w.pobj;
    let mut env = AliveAtWake {
        inner: &mut w.env,
        pager: pobj,
        seen: None,
    };
    let mut mem = kcore::vmofam::Single::new(&mut w.mm, &mut w.vmos, &mut w.jobs);
    pager_died(&mut env, &mut mem, pobj);
    assert_eq!(
        env.seen,
        Some(false),
        "the waiters were ended while the pager was still alive: a wait that began then would never be ended"
    );
}

/// NR1: a call that needs a run of pages asks for them in one request: the byte length is the run's, as far as the VMO goes; a later waiter of a page inside the run
/// is asked for on its own (the first request was one entry, the page's).
#[test]
fn a_call_that_needs_a_run_asks_the_pager_for_the_run_in_one_request() {
    let mut w = world();
    let (vmo, _vh) = w.pager_vmo(0x77, 8);
    w.begin_run(10, vmo, 2, 4).unwrap();
    w.begin_run(11, vmo, 6, 9).unwrap();
    w.begin(12, vmo, 3).unwrap();
    assert_eq!(
        w.requests(),
        vec![
            [0x77, 2 * 4096, 4 * 4096, abi::pager::READ, 0],
            [0x77, 6 * 4096, 2 * 4096, abi::pager::READ, 0],
            [0x77, 3 * 4096, 4096, abi::pager::READ, 0],
        ],
        "the run in one request (clamped to the VMO's end), a waiter of a page inside it asked on its own, first come first"
    );
}

// ---- NR3: a supply whose destination is held off after some pages moved waits for the holder and goes on from where it stopped ----

/// A supply of three batches (96 pages) begun and its walk run; the call's state and the endings its steps returned.
struct SupplyRun {
    call: SupplyCall,
    prog: SupplyProgress,
    endings: Vec<Ending>,
}

impl SupplyRun {
    fn begin(w: &mut W, vh: u64, sh: u64, pages: u64) -> SupplyRun {
        let mut call = SupplyCall::EMPTY;
        pager_supply_begin(
            ksys::pager::Caller::of(&w.us, 1).unwrap(),
            &mut kcore::vmofam::Single::new(&mut w.mm, &mut w.vmos, &mut w.jobs),
            [w.pager, vh, 0, pages * 4096, sh, 0],
            &mut call,
        )
        .unwrap();
        w.run_walk(call.walk);
        SupplyRun {
            call,
            prog: SupplyProgress::default(),
            endings: vec![],
        }
    }
    /// One step, its ending kept (and its waits ended).
    fn step(&mut self, w: &mut W) -> SupplyOutcome {
        let o = pager_supply_step(
            &mut kcore::vmofam::Single::new(&mut w.mm, &mut w.vmos, &mut w.jobs),
            &self.call,
            &mut self.prog,
        );
        if let Some(e) = pager_supply_ending(&self.call, &mut self.prog) {
            end_waits(&mut w.env, &e);
            self.endings.push(e);
        }
        o
    }
    fn end(&self, w: &mut W) {
        pager_supply_end(
            &mut kcore::vmofam::Single::new(&mut w.mm, &mut w.vmos, &mut w.jobs),
            &self.call,
        );
    }
}

/// The pages the endings name, each once and from the first, as the batches moved them.
fn assert_endings_tile(endings: &[Ending], upto: u64) {
    let mut at = 0;
    for e in endings {
        assert_eq!(
            e.first, at,
            "an ending starts where the last one stopped: no page named twice"
        );
        assert!(e.end > e.first);
        at = e.end;
    }
    assert_eq!(at, upto, "every page moved was named by an ending");
}

/// NR3 (host): the destination gets a holder after the first batch. The step reports `Wait` with the fence need posted, the pages moved stay supplied, the
/// source's mark stays up and the waits of the first batch have ended already; once the holder ends the supply goes on from the pages moved and every page
/// is supplied once.
#[test]
fn a_supply_held_off_part_way_waits_and_resumes_from_where_it_stopped() {
    let mut w = world();
    let (src, sh) = w.source(96, 7);
    let (pv, vh) = w.pager_vmo(5, 96);
    w.begin(10, pv, 0).unwrap(); // a thread waits for page 0 (the first batch's)
    w.begin(11, pv, 80).unwrap(); // and one for page 80 (the last batch's)
    let mut run = SupplyRun::begin(&mut w, vh, sh, 96);
    assert_eq!(
        run.step(&mut w),
        SupplyOutcome::More,
        "the first batch moved"
    );
    assert_eq!(
        w.woken(),
        vec![10],
        "the first batch's waiter is woken at once, not at the supply's end"
    );
    // the holder: a range call on the destination, put up between two batches
    assert_eq!(w.vmos.range_begin(&mut w.jobs, pv, 90, 96, None), Ok(true));
    for _ in 0..3 {
        assert_eq!(
            run.step(&mut w),
            SupplyOutcome::Wait,
            "held off part-way: the call waits"
        );
        let need = w
            .vmos
            .take_need()
            .expect("the refusal posted the fence's need");
        assert_eq!(need.vmo, w.vmos.vr(pv));
        assert_eq!(
            run.prog.cur.done, 32,
            "nothing of the held batch was applied, and no batch went back to 0"
        );
        assert_eq!(w.vmos.committed_pages(pv), Some(32));
        assert_eq!(
            w.vmos.committed_pages(src),
            Some(64),
            "the batch's frames went back to the source"
        );
        assert!(
            w.vmos.is_walking(src),
            "the supply is in progress: its mark stays up"
        );
    }
    w.vmos.range_end(&mut w.mm, &mut w.jobs, pv, true);
    assert_eq!(run.step(&mut w), SupplyOutcome::More);
    assert_eq!(run.step(&mut w), SupplyOutcome::Done(Ok(())));
    run.end(&mut w);
    assert!(!w.vmos.is_walking(src));
    assert_eq!(
        w.vmos.committed_pages(pv),
        Some(96),
        "every page supplied once"
    );
    assert_eq!(w.vmos.committed_pages(src), Some(0));
    assert_endings_tile(&run.endings, 96);
    assert_eq!(
        w.woken(),
        vec![11],
        "the later page's waiter is woken by the batch that moved it, once"
    );
    let mut buf = vec![0u8; 96 * 4096];
    w.vmos.read(&mut w.mm, pv, 0, &mut buf).unwrap();
    assert!(buf.iter().all(|&b| b == 7), "every page reads back right");
}

/// NR3 (host; STR22: a pager's VMO is cut by its content size, its size never moves): a destination whose file was cut below the range while the supply waited: the pages past the new
/// end are not supplied and the call answers what a fresh supply of them does, and the pages moved before stay supplied.
#[test]
fn a_supply_held_off_part_way_by_a_cut_answers_what_a_fresh_supply_does() {
    use kcore::aspace::FileAt;
    let mut w = world();
    let (_, sh) = w.source(96, 7);
    let (pv, vh) = w.pager_vmo(5, 96);
    let mut run = SupplyRun::begin(&mut w, vh, sh, 96);
    assert_eq!(run.step(&mut w), SupplyOutcome::More);
    let mut at = FileAt::NEW;
    while !w
        .vmos
        .set_content_size_step(&mut w.mm, &mut w.jobs, pv, 40 * 4096, 7, &mut at)
        .unwrap()
    {}
    assert_eq!(at.cut_range(), Some((40, 96)));
    assert_eq!(run.step(&mut w), SupplyOutcome::Wait);
    w.vmos
        .file_cut_run(&mut w.mm, &mut w.jobs, pv)
        .expect("the cut's drop of pages");
    let mut done = run.step(&mut w);
    for _ in 0..8 {
        if matches!(done, SupplyOutcome::Done(_)) {
            break;
        }
        done = run.step(&mut w);
    }
    assert_eq!(done, SupplyOutcome::Done(Ok(())), "{done:?}");
    run.end(&mut w);
    assert_eq!(
        w.vmos.committed_pages(pv),
        Some(40),
        "the file's end is where the cut put it: no page past it is supplied, the ones before stay"
    );
}

/// NR3 (host): a destination held off before any page moved is not a wait inside the call: the supply is refused with nothing changed, its need posted, and
/// the call is made again once the holder ends (the kernel's remake).
#[test]
fn a_supply_held_off_at_its_first_batch_is_made_again_not_waited_for() {
    let mut w = world();
    let (src, sh) = w.source(96, 7);
    let (pv, vh) = w.pager_vmo(5, 96);
    let mut run = SupplyRun::begin(&mut w, vh, sh, 96);
    assert_eq!(w.vmos.range_begin(&mut w.jobs, pv, 90, 96, None), Ok(true));
    assert_eq!(run.step(&mut w), SupplyOutcome::Done(Err(ksys::refuse())));
    run.end(&mut w);
    assert!(w.vmos.take_need().is_some());
    assert_eq!(w.vmos.committed_pages(src), Some(96), "nothing moved");
    assert!(run.endings.is_empty());
}

/// NR3 (host): the destination is destroyed while the supply waits for its holder: the next step answers what a fresh supply to a VMO that is gone would
/// (`BadHandle`), the pages moved before stay moved (they went with the VMO, which took its frames back), the source's mark is taken down by the call's end, and no
/// frame is lost.
#[test]
fn a_supply_whose_destination_is_destroyed_while_it_waits_answers_bad_handle() {
    let mut w = world();
    let (src, sh) = w.source(96, 7);
    let (pv, vh) = w.pager_vmo(5, 96);
    let mut run = SupplyRun::begin(&mut w, vh, sh, 96);
    assert_eq!(run.step(&mut w), SupplyOutcome::More);
    assert_eq!(w.vmos.range_begin(&mut w.jobs, pv, 90, 96, None), Ok(true));
    assert_eq!(run.step(&mut w), SupplyOutcome::Wait);
    w.vmos.range_end(&mut w.mm, &mut w.jobs, pv, true);
    let _ = w.vmos.release(&mut w.mm, &mut w.jobs, pv);
    assert_eq!(
        run.step(&mut w),
        SupplyOutcome::Done(Err(Status::BadHandle)),
        "the destination is gone"
    );
    run.end(&mut w);
    assert!(!w.vmos.is_walking(src), "the source's mark is down");
    assert_eq!(
        w.vmos.committed_pages(src),
        Some(64),
        "what did not move stays with the source"
    );
    assert_endings_tile(&run.endings, 32);
}

/// STR7: the memory worker's settle of a file's NO_HOLDERS (`Owed::Holders`): the last holder's end leaves one note, the worker's take raises the level on the maker's object, and a holder
/// that came back before it ran (the count is read again under the maker's `OBJ`) leaves it down.
#[test]
fn the_workers_settle_raises_no_holders_only_while_nothing_holds_the_file() {
    use kcore::aspace::{FileAt, Hold};
    let mut w = world();
    let id = w.vmos.create(&mut w.jobs, 1);
    let mut at = FileAt::NEW;
    assert!(w
        .vmos
        .set_content_size_step(&mut w.mm, &mut w.jobs, id.id, 10, 1, &mut at)
        .unwrap());
    let h = w.vmo_handle(id.id, Rights::SAME);
    let obj = {
        let p = w.us.shared.procs.get(&1).unwrap();
        let (_, o, _, _) =
            ipc::vmo_object_of(&w.us.shared.reg, &p.handles, Handle(h), Rights::NONE).unwrap();
        o
    };
    // the claim, as `ksys::stream::claim` makes it (STR15)
    assert!(matches!(w.vmos.file_claim(id.id, obj, &mut 1), Ok(Some(_))));
    let level = |w: &W| {
        ipc::signals_of_object(&w.us.shared.reg, obj).unwrap() & abi::signals::NO_HOLDERS != 0
    };
    // (flags: SERVER, level down because a holder exists)
    w.env.settle_flags(obj, &mut |fl| {
        *fl |= ipc::vmo_obj::SERVER;
        true
    });
    assert!(!level(&w));
    assert!(w.vmos.file_out_add(id.id, Hold::NONE));
    w.vmos.file_out_drop(id.id, Hold::NONE);
    assert!(w.vmos.has_notices(), "the last end left a note");
    assert!(pager_send_notice(
        &mut w.env,
        &mut kcore::vmofam::Single::new(&mut w.mm, &mut w.vmos, &mut w.jobs)
    ));
    assert!(level(&w), "the worker raised the level");
    // a holder back before the worker ran: the note finds the count and leaves the level down
    assert!(w.vmos.file_out_add(id.id, Hold::NONE));
    w.env.settle_flags(obj, &mut |fl| {
        *fl &= !ipc::vmo_obj::NO_HOLDERS;
        true
    });
    w.vmos.file_out_drop(id.id, Hold::NONE);
    assert!(w.vmos.file_out_add(id.id, Hold::NONE));
    assert!(pager_send_notice(
        &mut w.env,
        &mut kcore::vmofam::Single::new(&mut w.mm, &mut w.vmos, &mut w.jobs)
    ));
    assert!(!level(&w), "a holder that came back keeps the level down");
}

/// STR3, STR22: the answer of `pager_query_dirty` begins with a header of `abi::pager::DIRTY_HEADER_BYTES` bytes, the content size and `modified_ns`, before the pairs, for every pager's VMO (each is a file); the
/// buffer is checked for the header even with no entries, so a buffer too short for it is refused.
#[test]
fn the_dirty_query_of_a_file_vmo_has_a_header_with_the_size_and_the_time() {
    use kcore::aspace::Access;
    use kcore::pagetable::Perms;
    let mut w = world();
    let (src, sh) = w.source(1, 9);
    let (pv, vh) = w.file_pager_vmo(5, 6000);
    w.grant(pv, 0, 2);
    w.supply(vh, 0, 4096, sh, 0).unwrap();
    let _ = src;
    let user_rw = Perms {
        user: true,
        ..Perms::RW
    };
    let vr_pv = w.vmos.vr(pv);
    let buf = w.vmos.create(&mut w.jobs, 1).id;
    let vr_buf = w.vmos.vr(buf);
    {
        let a = w.us.shared.procs.get(&1).unwrap().aspace.held_mut();
        a.map_region(&mut w.vmos, 0x50_0000, 1, vr_pv, 0, user_rw)
            .unwrap();
        a.handle_fault(
            &mut w.mm,
            &mut w.vmos,
            &mut w.jobs,
            0x50_0000,
            Access::Write,
        )
        .unwrap();
        a.map_region(&mut w.vmos, 0x40_0000, 1, vr_buf, 0, user_rw)
            .unwrap();
        a.handle_fault(
            &mut w.mm,
            &mut w.vmos,
            &mut w.jobs,
            0x40_0000,
            Access::Write,
        )
        .unwrap();
    }
    let words = |w: &mut W, n: usize| -> Vec<u64> {
        let mut got = vec![0u8; n * 8];
        w.vmos.read(&mut w.mm, buf, 0, &mut got).unwrap();
        got.chunks(8)
            .map(|c| u64::from_le_bytes(c.try_into().unwrap()))
            .collect()
    };
    // one run: the header (6000 bytes, changed at 42), then the pair
    let r = w.query_dirty([w.pager, vh, 0, 2 * 4096, 0x40_0000, 4]);
    assert_eq!(r, Ok((1, 1)));
    assert_eq!(words(&mut w, 4), vec![6000, 42, 0, 4096]);
    // no entries: the header alone, and a buffer for it is required
    let r = w.query_dirty([w.pager, vh, 0, 2 * 4096, 0x40_0000, 0]);
    assert_eq!(r, Ok((0, 1)));
    assert_eq!(words(&mut w, 2), vec![6000, 42]);
    assert!(w
        .query_dirty([w.pager, vh, 0, 2 * 4096, 0x7000_0000, 0])
        .is_err());
    // a buffer whose last 8 bytes are the page's, with no entries asked: the header does not fit, so it is refused and nothing is written (the page's `buf` mapping ends there)
    let words_before = words(&mut w, 2);
    assert!(w
        .query_dirty([w.pager, vh, 0, 2 * 4096, 0x40_0000 + 4096 - 8, 0])
        .is_err());
    assert_eq!(words(&mut w, 2), words_before);
    // a window past the end of the file but inside the VMO is fine (the whole VMO is 2^26 pages)
    let r = w.query_dirty([w.pager, vh, 100 * 4096, 4096, 0x40_0000, 1]);
    assert_eq!(r, Ok((0, 0)));
}

/// STR22 (the checks of `query_args` come before the query): a `pager_query_dirty` refused for its buffer changes nothing, **the pager's notice is not re-armed by it** (the query re-arms it), with no entries asked
/// as with some; a good query re-arms it (the control).
#[test]
fn a_refused_dirty_query_does_not_rearm_the_pagers_notice() {
    use kcore::aspace::Access;
    use kcore::pagetable::Perms;
    let mut w = world();
    let (src, sh) = w.source(3, 9);
    let (pv, vh) = w.file_pager_vmo(5, 3 * 4096);
    w.grant(pv, 0, 3);
    w.supply(vh, 0, 3 * 4096, sh, 0).unwrap();
    let _ = src;
    let user_rw = Perms {
        user: true,
        ..Perms::RW
    };
    let vr_pv = w.vmos.vr(pv);
    let buf = w.vmos.create(&mut w.jobs, 1).id;
    let vr_buf = w.vmos.vr(buf);
    {
        let a = w.us.shared.procs.get(&1).unwrap().aspace.held_mut();
        a.map_region(&mut w.vmos, 0x50_0000, 3, vr_pv, 0, user_rw)
            .unwrap();
        a.map_region(&mut w.vmos, 0x40_0000, 1, vr_buf, 0, user_rw)
            .unwrap();
        a.handle_fault(
            &mut w.mm,
            &mut w.vmos,
            &mut w.jobs,
            0x40_0000,
            Access::Write,
        )
        .unwrap();
    }
    let store = |w: &mut W, page: u64| {
        let a = w.us.shared.procs.get(&1).unwrap().aspace.held_mut();
        a.handle_fault(
            &mut w.mm,
            &mut w.vmos,
            &mut w.jobs,
            0x50_0000 + page * 4096,
            Access::Write,
        )
        .unwrap();
        pager_send_notices(
            &mut w.env,
            &mut kcore::vmofam::Single::new(&mut w.mm, &mut w.vmos, &mut w.jobs),
        );
    };
    store(&mut w, 0);
    assert_eq!(w.requests().len(), 1, "told of the first dirty page");
    // refused for the buffer, no entries and some: nothing changes, the notice stays spent
    for entries in [0u64, 4] {
        assert!(w
            .query_dirty([w.pager, vh, 0, 3 * 4096, 0x7000_0000, entries])
            .is_err());
    }
    store(&mut w, 1);
    assert!(
        w.requests().is_empty(),
        "a refused query did not re-arm the notice"
    );
    // a good query does
    assert!(w
        .query_dirty([w.pager, vh, 0, 3 * 4096, 0x40_0000, 4])
        .is_ok());
    store(&mut w, 2);
    assert_eq!(w.requests().len(), 1, "a good query re-arms it");
}

/// Take page `p` of VMO `id` out to swap slot `slot`, as the swap-out path does (the frame is freed here).
fn swap_page_out(w: &mut W, id: u64, p: u64, slot: u64) {
    let pfn = w
        .vmos
        .swap_out_page(id, p, slot, &|f| w.mm.db.is_pinned(f))
        .expect("the page is clean and unpinned");
    w.mm.db.dec(pfn).unwrap();
}

/// Read page `p` of VMO `id` back from its slot, as the swap pager's reply does.
fn swap_page_in(w: &mut W, id: u64, p: u64) {
    let pfn = w.mm.db.alloc().unwrap();
    assert!(w.vmos.swap_in_page(id, p, pfn).is_some());
}

/// T389: a source page that is out on swap is committed (as `vmo_read` counts it): `pager_supply` does not refuse BAD_STATE for it. The pages before it move,
/// the swap need for it is posted (the run left to move is its `pages`), the call waits for the page and goes on from it once it is back.
#[test]
fn a_source_page_out_on_swap_is_waited_for_and_the_supply_goes_on() {
    let mut w = world();
    let (src, sh) = w.source(3, 7);
    let (pv, vh) = w.pager_vmo(5, 4);
    swap_page_out(&mut w, src, 1, 41);
    let mut run = SupplyRun::begin(&mut w, vh, sh, 3);
    assert_eq!(run.step(&mut w), SupplyOutcome::Wait);
    let need = w.vmos.take_need().expect("the swap need was posted");
    assert_eq!((need.vmo.id, need.page, need.pages), (src, 1, 2));
    assert_eq!(
        w.vmos.committed_pages(pv),
        Some(1),
        "the page before it moved"
    );
    // (the source's mark is up: nothing swaps the page out again between its read and the move)
    swap_page_in(&mut w, src, 1);
    assert!(w
        .vmos
        .swap_out_page(src, 1, 42, &|f| w.mm.db.is_pinned(f))
        .is_none());
    assert_eq!(run.step(&mut w), SupplyOutcome::Done(Ok(())));
    run.end(&mut w);
    assert_eq!(w.vmos.committed_pages(pv), Some(3));
    assert_endings_tile(&run.endings, 3);
}

/// T389: a source page that was never written, or was decommitted, stays BAD_STATE, and no need is posted: the kernel does not wait.
#[test]
fn a_source_page_never_written_or_decommitted_is_still_bad_state() {
    let mut w = world();
    let (_, vh) = w.pager_vmo(5, 4);
    let (src, sh) = w.source(3, 7);
    w.vmos.decommit(&mut w.mm, &mut w.jobs, src, 1, 1).unwrap();
    assert_eq!(w.supply(vh, 0, 3 * 4096, sh, 0), Err(Status::BadState));
    assert!(
        w.vmos.take_need().is_none(),
        "a plain refusal: no need is posted"
    );
    // a RESERVE source whose page was never committed
    let job = w.jobs.create(JobId::ROOT, Limits::UNLIMITED).unwrap();
    let id = w
        .vmos
        .create_with(&mut w.jobs, 2, job, true, w.vmos.host_uids(1))
        .unwrap()
        .id;
    let sh = w.vmo_handle(id, Rights::VMO);
    assert_eq!(w.supply(vh, 0, 2 * 4096, sh, 0), Err(Status::BadState));
    assert!(w.vmos.take_need().is_none());
}

/// T389 sweep: each page of a run swapped out in turn is waited for and then supplied.
#[test]
fn each_page_of_a_run_swapped_out_in_turn_is_waited_for_then_supplied() {
    for p in 0..4u64 {
        let mut w = world();
        let (src, sh) = w.source(4, 7);
        let (pv, vh) = w.pager_vmo(5, 4);
        swap_page_out(&mut w, src, p, 100 + p);
        let mut run = SupplyRun::begin(&mut w, vh, sh, 4);
        assert_eq!(run.step(&mut w), SupplyOutcome::Wait, "page {p}");
        let need = w.vmos.take_need().expect("the swap need was posted");
        assert_eq!(
            (need.vmo.id, need.page, need.pages),
            (src, p, (4 - p) as u32)
        );
        assert_eq!(w.vmos.committed_pages(pv), Some(p), "the pages before it");
        swap_page_in(&mut w, src, p);
        assert_eq!(run.step(&mut w), SupplyOutcome::Done(Ok(())), "page {p}");
        run.end(&mut w);
        assert_eq!(w.vmos.committed_pages(pv), Some(4));
    }
}

/// T389: two or more pages out at once (and a run of them): each is waited for in turn, the call goes on from where it stopped, and each wait names the run left.
#[test]
fn several_pages_out_at_once_are_waited_for_in_turn_and_the_pages_after_move() {
    let mut w = world();
    let (src, sh) = w.source(6, 7);
    let (pv, vh) = w.pager_vmo(5, 6);
    for p in [1, 2, 4] {
        swap_page_out(&mut w, src, p, 100 + p);
    }
    let mut run = SupplyRun::begin(&mut w, vh, sh, 6);
    for (p, left, moved) in [(1u64, 5u64, 1u64), (2, 4, 2), (4, 2, 4)] {
        assert_eq!(run.step(&mut w), SupplyOutcome::Wait, "page {p}");
        let need = w.vmos.take_need().expect("the swap need was posted");
        assert_eq!((need.page, need.pages), (p, left as u32), "page {p}");
        assert_eq!(w.vmos.committed_pages(pv), Some(moved), "page {p}");
        swap_page_in(&mut w, src, p);
    }
    assert_eq!(run.step(&mut w), SupplyOutcome::Done(Ok(())));
    run.end(&mut w);
    assert_eq!(w.vmos.committed_pages(pv), Some(6));
    assert_endings_tile(&run.endings, 6);
}

/// T389: a source page out on swap whose destination page is supplied already is not waited for, and the page stays on swap with the source (the destination's page is left as it is).
#[test]
fn a_swapped_source_page_the_destination_has_is_not_waited_for() {
    let mut w = world();
    let (_, other) = w.source(1, 9);
    let (pv, vh) = w.pager_vmo(5, 4);
    w.supply(vh, 4096, 4096, other, 0).unwrap();
    let (src, sh) = w.source(3, 7);
    swap_page_out(&mut w, src, 1, 41);
    let mut run = SupplyRun::begin(&mut w, vh, sh, 3);
    assert_eq!(run.step(&mut w), SupplyOutcome::Done(Ok(())), "no wait");
    run.end(&mut w);
    assert!(w.vmos.take_need().is_none());
    assert_eq!(w.vmos.committed_pages(pv), Some(3));
    assert_eq!(
        w.vmos.swap_slot_at(src, 1),
        Some(41),
        "the source keeps its page, still on swap"
    );
    let mut b = [0u8; 1];
    w.vmos.read(&mut w.mm, pv, 4096, &mut b).unwrap();
    assert_eq!(b, [9], "the destination's page is left as it was");
}

/// T389: the run a supply's swap need asks the swap area to read ahead is the pages the destination lacks, in a row: it stops at a page the destination has (which is not
/// read back for nothing).
#[test]
fn the_swap_need_of_a_supply_asks_for_the_pages_the_destination_lacks_in_a_row() {
    let mut w = world();
    let (_, other) = w.source(1, 9);
    let (pv, vh) = w.pager_vmo(5, 6);
    w.supply(vh, 2 * 4096, 4096, other, 0).unwrap();
    let (src, sh) = w.source(6, 7);
    for p in [1, 3] {
        swap_page_out(&mut w, src, p, 100 + p);
    }
    let mut run = SupplyRun::begin(&mut w, vh, sh, 6);
    assert_eq!(run.step(&mut w), SupplyOutcome::Wait);
    let need = w.vmos.take_need().expect("the swap need was posted");
    assert_eq!(
        (need.page, need.pages),
        (1, 1),
        "page 2 of the destination is there: the run is the one page"
    );
    swap_page_in(&mut w, src, 1);
    assert_eq!(run.step(&mut w), SupplyOutcome::Wait);
    let need = w.vmos.take_need().expect("the swap need was posted");
    assert_eq!((need.page, need.pages), (3, 3), "pages 3 to 5 lack");
    swap_page_in(&mut w, src, 3);
    assert_eq!(run.step(&mut w), SupplyOutcome::Done(Ok(())));
    run.end(&mut w);
    assert_eq!(w.vmos.committed_pages(pv), Some(6));
}

/// T389: a supply that ends part-way (the swap read failed, the caller was killed: the kernel ends the call at the wait) leaves the pages it moved supplied (their waiters were
/// woken), the source's moved pages holes, and the pages not moved with the source, its mark down; the same call made again answers BAD_STATE (the moved pages are holes), and the call
/// for the pages not moved succeeds once the page is back.
#[test]
fn a_supply_ended_at_a_swap_wait_leaves_the_moved_pages_moved_and_the_rest_with_the_source() {
    let mut w = world();
    let (src, sh) = w.source(4, 7);
    let (pv, vh) = w.pager_vmo(5, 4);
    swap_page_out(&mut w, src, 2, 41);
    w.begin(10, pv, 1).unwrap(); // a thread waits for page 1 (moved) and one for page 3 (not)
    w.begin(11, pv, 3).unwrap();
    let mut run = SupplyRun::begin(&mut w, vh, sh, 4);
    assert_eq!(run.step(&mut w), SupplyOutcome::Wait);
    w.vmos.take_need().expect("the swap need was posted");
    assert_eq!(w.woken(), vec![10], "the moved page's waiter was woken");
    // (the call ends here: the mark goes)
    run.end(&mut w);
    assert!(!w.vmos.is_walking(src), "the source's mark is down");
    assert_eq!(
        w.vmos.committed_pages(pv),
        Some(2),
        "pages 0 and 1 stay supplied"
    );
    assert_eq!(
        w.supply(vh, 0, 4 * 4096, sh, 0),
        Err(Status::BadState),
        "the same call again: the moved pages are holes in the source"
    );
    assert!(w.vmos.take_need().is_none());
    // the pages not moved are the source's still: made again for them, with the page back, it moves them
    swap_page_in(&mut w, src, 2);
    assert_eq!(w.supply(vh, 2 * 4096, 2 * 4096, sh, 2 * 4096), Ok(()));
    assert_eq!(w.vmos.committed_pages(pv), Some(4));
    assert_eq!(w.woken(), vec![11]);
}

/// T394 (the pull rule): the count of the calls that have asked for leave and the idle-only revoke. **Busy from the first request to the call's end, however many calls** (the grants stay); the notice is owed
/// once, only after a busy answer, by the call that brings the count to zero; an idle revoke takes everything; an end with no begin changes nothing (the count saturates, no notice).
#[test]
fn the_idle_only_revoke_is_busy_while_a_call_has_asked_and_the_notice_is_owed_once_by_the_last_to_return(
) {
    let mut w = world();
    let (id, _h) = w.pager_vmo(5, 8);
    let vr = w.vmos.vr(id);
    let ask = |w: &mut W, begin: bool| {
        let mut mem = kcore::vmofam::Single::new(&mut w.mm, &mut w.vmos, &mut w.jobs);
        ksys::pager::ask_count(&mut w.env, &mut mem, vr, begin)
    };
    let revoke = |w: &mut W| w.vmos.trap_revoke_idle(&mut w.jobs, id, w.pid, (0, 8));
    // (no call: idle, a revoke takes the whole grant, and a begin and end with no busy answer owe nothing)
    assert!(ask(&mut w, true));
    assert!(!ask(&mut w, false), "no busy answer, no notice");
    assert!(w.requests().is_empty());
    // (two calls: busy for both, the grants stay; the first to return owes nothing, the last owes the notice)
    assert!(ask(&mut w, true));
    assert!(ask(&mut w, true));
    assert_eq!(w.vmos.asking_of(id), 2);
    assert_eq!(revoke(&mut w), Ok(None));
    assert_eq!(w.vmos.granted_pages(id), 8, "nothing taken");
    assert!(!ask(&mut w, false), "one call is still in progress");
    assert_eq!(revoke(&mut w), Ok(None));
    assert!(w.requests().is_empty());
    assert!(
        ask(&mut w, false),
        "the last one returns: the notice is written"
    );
    assert_eq!(
        w.requests(),
        vec![[5, 0, 0, abi::pager::GRANT, abi::pager::UNUSED]]
    );
    // (idle again: the revoke takes it all, and the notice is not owed twice)
    assert_eq!(w.vmos.asking_of(id), 0);
    assert!(!ask(&mut w, false), "an end with no begin: nothing");
    assert_eq!(w.vmos.asking_of(id), 0, "the count never goes below 0");
    assert!(w.requests().is_empty());
    assert_eq!(revoke(&mut w), Ok(Some(8)));
    assert_eq!(w.vmos.granted_pages(id), 0);
}

/// T394 (round 6, S1): `ask_count`'s end sets the mark again when the notice cannot be written (here the pager has closed its end of the request channel, so the write fails): the call's return reports no notice
/// sent, and the next call of the file to return owes it. (Mutation-checked: `ask_count` without the `ask_rearm` makes the last assertion fail.)
#[test]
fn a_notice_the_write_of_ask_count_could_not_make_is_owed_again() {
    let mut w = world();
    let (id, _h) = w.pager_vmo(5, 8);
    let vr = w.vmos.vr(id);
    let ask = |w: &mut W, begin: bool| {
        let mut mem = kcore::vmofam::Single::new(&mut w.mm, &mut w.vmos, &mut w.jobs);
        ksys::pager::ask_count(&mut w.env, &mut mem, vr, begin)
    };
    assert!(ask(&mut w, true));
    assert_eq!(
        w.vmos.trap_revoke_idle(&mut w.jobs, id, w.pid, (0, 8)),
        Ok(None)
    );
    let p = w.us.shared.procs.get(&1).unwrap();
    p.handles
        .held_mut()
        .close(
            &mut kcore::ipc::Kobjs::new(&w.us.shared.reg, &mut w.us.sec),
            Handle(w.chan),
        )
        .unwrap();
    assert!(!ask(&mut w, false), "the notice could not be written");
    assert_eq!(w.vmos.asking_of(id), 0);
    assert!(w.vmos.ask_begin(id));
    assert!(
        w.vmos.ask_end(id),
        "the mark was set again: the next call to return owes the notice"
    );
}

/// T394 (S2): a notice that could not be written is not lost: `ask_rearm` sets the mark again, so the next call of the file to return owes it (and a rearm of a file nobody asked about is harmless).
#[test]
fn a_notice_that_could_not_be_written_is_owed_again_by_the_next_call_to_return() {
    let mut w = world();
    let (id, _h) = w.pager_vmo(5, 8);
    assert!(w.vmos.ask_begin(id));
    assert_eq!(
        w.vmos.trap_revoke_idle(&mut w.jobs, id, w.pid, (0, 8)),
        Ok(None)
    );
    assert!(w.vmos.ask_end(id), "owed once");
    assert!(!w.vmos.ask_end(id), "and not twice");
    w.vmos.ask_rearm(id);
    assert!(w.vmos.ask_begin(id));
    assert!(
        w.vmos.ask_end(id),
        "the mark was set again: owed by the next call to return"
    );
    assert!(w.vmos.ask_begin(id));
    assert!(!w.vmos.ask_end(id), "and only once");
}

/// T394 (the pull rule, no lost wake): a busy answer and the end of the call race under shuttle, **on the real `Vmos`** under one lock standing for the family's: the pager's idle-only revoke and a call's begin and end,
/// in every order shuttle explores. Whatever the order: **a busy answer is always followed by exactly one notice owed** (the call that answers busy has not returned yet, so its end sees the mark), **an idle answer owes
/// none**, and the grants are taken exactly when the answer is idle. The negative control is `Vmos::ask_end` that does not look at the mark (the call's return then owes nothing: the room that parked for the busy answer
/// is never looked at again): the model fails with it (checked by hand with the line changed; recorded in STR10).
#[test]
fn a_busy_answer_and_the_end_of_the_call_lose_no_wake_in_every_order() {
    use shuttle::sync::{Arc as SArc, Mutex as SMutex};
    struct Fam {
        w: W,
        id: u64,
        pid: u64,
    }
    // (the world is not `Send`: the model holds it behind a pointer the test itself owns, used only under the lock)
    struct Cell(SMutex<Fam>);
    unsafe impl Send for Cell {}
    unsafe impl Sync for Cell {}
    shuttle::check_random(
        || {
            let mut w = world();
            let (id, _h) = w.pager_vmo(5, 8);
            let pid = w.pid;
            let fam = SArc::new(Cell(SMutex::new(Fam { w, id, pid })));
            let (a, b) = (fam.clone(), fam.clone());
            let call = shuttle::thread::spawn(move || {
                {
                    let mut g = a.0.lock().unwrap();
                    let id = g.id;
                    g.w.vmos.ask_begin(id);
                }
                // (the call's work, between its begin and its end)
                shuttle::thread::yield_now();
                let mut g = a.0.lock().unwrap();
                let id = g.id;
                g.w.vmos.ask_end(id)
            });
            let pager = shuttle::thread::spawn(move || {
                let mut g = b.0.lock().unwrap();
                let (id, pid) = (g.id, g.pid);
                let w = &mut g.w;
                w.vmos
                    .trap_revoke_idle(&mut w.jobs, id, pid, (0, 8))
                    .unwrap()
            });
            let owed = call.join().unwrap();
            let answer = pager.join().unwrap();
            match answer {
                None => assert!(
                    owed,
                    "a busy answer was given and the call's end owes no notice: a lost wake"
                ),
                Some(n) => {
                    assert_eq!(n, 8, "an idle answer takes the grants");
                    assert!(!owed, "no busy answer, and a notice is owed");
                }
            }
        },
        2000,
    );
}

/// HR1: `pager_create` charges the job [`ipc::PAGER_CLOSE_BYTES`] for the queued close of its kernel end, last; a job with one byte less room than a pager
/// takes is told QUOTA, and is left holding nothing.
#[test]
fn a_pagers_close_is_paid_for_at_its_creation_and_refused_as_quota() {
    let mut w = world();
    let held = |w: &W| w.jobs.usage(JobId::ROOT).unwrap().kernel_bytes;
    let before = held(&w);
    pager_create(&mut w.us, &mut w.jobs, 1, [0; 6]).unwrap();
    let one = held(&w) - before;
    assert!(one >= ipc::PAGER_CLOSE_BYTES, "the close is charged");
    w.jobs
        .set_limits(
            JobId::ROOT,
            Limits {
                kernel_bytes: before + 2 * one - 1,
                ..Limits::UNLIMITED
            },
        )
        .unwrap();
    assert_eq!(
        pager_create(&mut w.us, &mut w.jobs, 1, [0; 6]),
        Err(Status::Quota)
    );
    assert_eq!(w.bury().len(), 1, "the refused pager goes again");
    assert_eq!(held(&w), before + one, "a refused pager holds nothing");
}
