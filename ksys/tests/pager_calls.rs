//! Pager calls on the host (MM9): the channel and the requests on it (once per page), supply moving frames and waking the waiters, failure,
//! and a destroyed pager failing every wait.
use abi::rights::Rights;
use abi::status::Status;
use abi::Handle;
use kcore::aspace::{AddressSpace, PagerNeed, Vmos};
use kcore::frame::FrameDb;
use kcore::ipc::{self, Quota};
use kcore::job::{JobId, Jobs};
use kcore::pagetable::PageTable;
use kcore::Mm;
use ksys::pager::*;
use ksys::{Machine, ProcState, Process, UserState};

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
}

/// A running process `pid` with an empty address space.
fn new_process(mm: &mut Mm<FakeMem>, kernel: &PageTable, pid: u64) -> Process {
    let mut space = AddressSpace::new(PageTable::new_with_kernel_half(mm, kernel).unwrap());
    space.set_owner_fresh(pid); // (the lists of mappings name processes: the walks find a space by its owner, T335)
    Process {
        live_tids: Default::default(),
        aspace: std::sync::Arc::new(klock::aslock::AsCell::new(pid, space)),
        handles: kcore::fbox::FBox::try_new(klock::htcell::HtCell::standalone(0, 64))
            .ok()
            .expect("a handle table"),
        tag: kcore::asid::AsTag { asid: 1, gen: 1 },
        vmos: Vec::new(),
        entry: 0,
        arg: 0,
        exit_code: None,
        teardown_deferred: false,
        teardown_next: None,
        kernel_end: None,
        exc_channel: None,
        start_sp: 0,
        obj: None,
        state: ProcState::Running,
        detached: false,
        killed: None,
        stopped: false,
        job: JobId::ROOT,
        stacks: Default::default(),
        stack_hint: 0,
        libsys: Default::default(),
        clock: 0,
    }
}

fn world() -> W {
    let mut mm = Mm {
        db: FrameDb::new(3000, 400),
        mem: FakeMem::default(),
    };
    let kernel = PageTable::new(&mut mm).unwrap();
    let mut us = UserState::new();
    ksys::put_process(&mut us.procs, 1, new_process(&mut mm, &kernel, 1));
    let mut jobs = Jobs::new();
    us.pagers.reserve_room(2048).unwrap();
    let (pager, chan) = pager_create(&mut us, &mut jobs, 1, [0; 6]).unwrap();
    W {
        mm,
        vmos: Vmos::new(),
        jobs,
        us,
        pager,
        chan,
        tlb: Tlb::default(),
    }
}

impl W {
    /// Close process 1's handle `pager` to a pager object, its last, and do what the kernel does with the objects that destruction leaves (`bury`): each
    /// destroyed pager's body (its id and its request channel's kernel end, OSP5 item 4) goes to `pager_destroyed`. Returns the bodies.
    fn destroy_pager(&mut self, pager: u64) -> Vec<ipc::PagerObj> {
        let p = self.us.procs.get_mut(&1).unwrap();
        p.handles
            .held_mut()
            .close(
                &mut kcore::ipc::Kobjs::new(&mut self.us.reg, &mut self.us.sec),
                Handle(pager),
            )
            .unwrap();
        let mut bodies = Vec::new();
        for obj in self.us.objs().take_cleanups() {
            if let ipc::KObj::Pager(b) = obj {
                bodies.push(b);
            }
        }
        for &b in &bodies {
            pager_destroyed(
                &mut self.us,
                &mut kcore::vmofam::Single::new(&mut self.mm, &mut self.vmos, &mut self.jobs),
                b,
            );
        }
        bodies
    }

    /// A VMO handle in process 1 for store id `id`.
    fn vmo_handle(&mut self, id: u64, rights: Rights) -> u64 {
        let p = self.us.procs.get_mut(&1).unwrap();
        ipc::vmo_object_create_with(
            &mut kcore::ipc::Kobjs::new(&mut self.us.reg, &mut self.us.sec),
            p.handles.held_mut(),
            id,
            rights,
            &mut Quota::new(&mut self.jobs, kcore::job::Payer::unpoliced(JobId::ROOT)),
        )
        .unwrap()
        .0
    }
    fn pager_vmo(&mut self, key: u64, pages: u64) -> (u64, u64) {
        let id = self
            .vmos
            .create_pager_in(&mut self.jobs, pages, JobId::ROOT, 1, key);
        (id, self.vmo_handle(id, Rights::PAGER_VMO))
    }
    /// An anonymous VMO of `pages` committed pages that hold `fill`.
    fn source(&mut self, pages: u64, fill: u8) -> (u64, u64) {
        let id = self.vmos.create(&mut self.jobs, pages);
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
        let mut out = Vec::new();
        self.us
            .pagers
            .drain_woken(&mut |w| out.extend_from_slice(w));
        out.sort();
        out
    }
    fn begin(&mut self, tid: u64, vmo: u64, page: u64) -> Result<(), Status> {
        pager_wait_begin(
            &mut self.us,
            &mut kcore::vmofam::Single::new(&mut self.mm, &mut self.vmos, &mut self.jobs),
            tid,
            PagerNeed {
                pager: 1,
                vmo,
                page,
            },
        )
    }
    fn requests(&mut self) -> Vec<[u64; 5]> {
        let p = self.us.procs.get_mut(&1).unwrap();
        let mut out = vec![];
        while let Ok(r) = ipc::channel_read_in(
            &mut kcore::ipc::Kobjs::new(&mut self.us.reg, &mut self.us.sec),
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
        let mut every = ksys::Spaces::every(&self.us.procs).unwrap();
        pager_supply(
            &mut self.us,
            &mut every,
            &mut kcore::vmofam::Single::new(&mut self.mm, &mut self.vmos, &mut self.jobs),
            &mut self.tlb,
            1,
            a,
        )
    }
    /// `pager_query_dirty` by process 1, its own space held.
    fn query_dirty(&mut self, a: [u64; 6]) -> Result<(u64, u64), Status> {
        let mut own = ksys::Spaces::one(&self.us.procs, 1);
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
        let mut every = ksys::Spaces::every(&self.us.procs).unwrap();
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
        assert!(pager_wait_done(&w.us, t));
        assert_eq!(pager_wait_end(&mut w.us, t), Some(Ok(())));
    }
    assert_eq!(w.us.pagers.waits(), 0);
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
    assert_eq!(pager_wait_end(&mut w.us, 10), Some(Err(Status::TimedOut)));
    w.requests();
    w.begin(11, vmo, 0).unwrap();
    assert_eq!(w.requests().len(), 1, "a new wait asks again");
}

/// OSP5 item 4 (OD316): the kernel's end of a pager's request channel is the pager object's own state, under its lock: found through the object (the pager's
/// id names the object, `Pagers::object`), a channel end in the kernel's table whose peer is the user end the caller got, and handed over with the object's
/// body when the object is destroyed, which closes it; then the pager names no object and no end.
#[test]
fn a_pager_s_request_channel_end_is_its_object_s_and_goes_with_it() {
    let mut w = world();
    let obj = w.us.pagers.object(1).expect("the pager names its object");
    let p1 = w.us.procs.get(&1).unwrap();
    assert_eq!(
        p1.handles.held_ref().get(Handle(w.pager)).unwrap().obj,
        obj,
        "the object the caller's handle names"
    );
    let end = ipc::pager_end(&kcore::ipc::Kobjs::new(&mut w.us.reg, &mut w.us.sec), obj)
        .expect("the object keeps its end");
    assert_eq!(pager_end(&w.us, 1), Some(end));
    let kobj =
        w.us.ktable
            .get(end)
            .expect("a handle in the kernel's table")
            .obj;
    let user = p1.handles.held_ref().get(Handle(w.chan)).unwrap().obj;
    assert_eq!(
        kcore::ipc::Kobjs::new(&mut w.us.reg, &mut w.us.sec)
            .with_obj(kobj, |o| kcore::object::Object::peer(o))
            .flatten(),
        Some(user),
        "the other end of the caller's channel"
    );
    let pager = w.pager;
    let bodies = w.destroy_pager(pager);
    assert_eq!(
        bodies,
        vec![ipc::PagerObj { id: 1, end }],
        "the body brings the end"
    );
    assert!(w.us.ktable.get(end).is_err(), "the end is closed");
    assert_eq!(w.us.pagers.object(1), None);
    assert_eq!(pager_end(&w.us, 1), None);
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
    assert_eq!(pager_wait_end(&mut w.us, 10), Some(Err(Status::PeerClosed)));
    assert_eq!(pager_wait_end(&mut w.us, 11), Some(Err(Status::PeerClosed)));
    assert_eq!(w.begin(12, vmo, 0), Err(Status::PeerClosed));
    assert_eq!(w.us.pagers.waits(), 0);
}

#[test]
fn a_closed_channel_fails_the_waiters_and_a_full_one_keeps_the_request_pending() {
    let mut w = world();
    let (vmo, _) = w.pager_vmo(1, 1024);
    // fill the channel: requests that do not fit stay pending, and the waiters stay registered
    let mut sent = 0;
    for t in 0..(abi::limits::MAX_QUEUED_MSGS as u64 + 5) {
        w.begin(100 + t, vmo, t).unwrap();
        sent += 1;
    }
    assert!(sent > 0);
    assert!(w.us.pagers.any_unsent(), "the channel is full");
    let before = w.us.pagers.waits();
    assert_eq!(before as u64, abi::limits::MAX_QUEUED_MSGS as u64 + 5);
    // the pager reads some: a flush writes the rest
    let got = w.requests();
    assert!(!got.is_empty());
    pager_flush(
        &mut w.us,
        &mut kcore::vmofam::Single::new(&mut w.mm, &mut w.vmos, &mut w.jobs),
        1,
    );
    assert!(w.woken().is_empty());
    // the pager closes its end of the channel: the next flush fails everything
    let p = w.us.procs.get_mut(&1).unwrap();
    p.handles
        .held_mut()
        .close(
            &mut kcore::ipc::Kobjs::new(&mut w.us.reg, &mut w.us.sec),
            Handle(w.chan),
        )
        .unwrap();
    assert_eq!(w.begin(1, vmo, 1000), Err(Status::PeerClosed));
    assert!(!w.us.pagers.exists(1));
    assert!(!w.woken().is_empty(), "the old waiters end with the pager");
}

#[test]
fn a_channel_closed_after_the_request_was_sent_kills_the_pager_for_waiters_and_newcomers() {
    let mut w = world();
    let (vmo, _) = w.pager_vmo(1, 4);
    w.begin(10, vmo, 0).unwrap();
    w.requests();
    assert!(!w.us.pagers.any_unsent(), "the request was written");
    let p = w.us.procs.get_mut(&1).unwrap();
    p.handles
        .held_mut()
        .close(
            &mut kcore::ipc::Kobjs::new(&mut w.us.reg, &mut w.us.sec),
            Handle(w.chan),
        )
        .unwrap();
    reap_closed_channels(
        &mut w.us,
        &mut kcore::vmofam::Single::new(&mut w.mm, &mut w.vmos, &mut w.jobs),
    );
    assert_eq!(w.woken(), vec![10], "the waiter fails");
    assert_eq!(pager_wait_end(&mut w.us, 10), Some(Err(Status::PeerClosed)));
    assert_eq!(w.begin(11, vmo, 0), Err(Status::PeerClosed));
}

#[test]
fn a_cancelled_wait_takes_its_request_and_a_supplied_page_is_not_waited_for() {
    let mut w = world();
    let (vmo, vh) = w.pager_vmo(1, 4);
    w.begin(10, vmo, 0).unwrap();
    w.begin(11, vmo, 0).unwrap();
    assert_eq!(w.us.pagers.pending_requests(), 1);
    assert_eq!(pager_wait_end(&mut w.us, 10), None);
    assert_eq!(
        w.us.pagers.pending_requests(),
        1,
        "another thread still waits"
    );
    assert_eq!(pager_wait_end(&mut w.us, 11), None);
    assert_eq!(
        w.us.pagers.pending_requests(),
        0,
        "nobody waits: nothing stays pending"
    );
    let (_, sh) = w.source(1, 3);
    w.supply(vh, 0, 4096, sh, 0).unwrap();
    assert_eq!(w.begin(12, vmo, 0), Ok(()));
    assert!(
        !w.us.pagers.waiting(12),
        "the page is there: nothing registered"
    );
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
    assert_eq!(
        s(&mut w, pg, vh, 3 * 4096, 2 * 4096, sh, 0),
        Err(Status::InvalidArgs),
        "past its end"
    );
    // a source without WRITE
    let ro = {
        let p = w.us.procs.get_mut(&1).unwrap();
        p.handles
            .held_mut()
            .duplicate(
                &mut kcore::ipc::Kobjs::new(&mut w.us.reg, &mut w.us.sec),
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
        ksys::put_process(&mut w.us.procs, pid, p);
    }
    let (src, sh) = w.source(2, 7);
    let (_, vh) = w.pager_vmo(5, 4);
    let user_rw = Perms {
        user: true,
        ..Perms::RW
    };
    // process 1 and 2 map the source and touch it; process 3 does not. Each ran on its own harts.
    for (pid, harts) in [(1u64, [1usize, 2]), (2, [3, 4]), (3, [5, 6])] {
        let p = w.us.procs.get_mut(&pid).unwrap();
        for h in harts {
            p.aspace.ran_on().note(h);
        }
        if pid != 3 {
            let a = p.aspace.held_mut();
            a.map_region(&mut w.vmos, 0x40_0000, 2, src, 0, user_rw)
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
/// pages clean; a shrink ends the waits for the pages it took.
#[test]
fn the_dirty_calls_tell_the_pager_list_the_runs_fence_the_harts_and_end_the_waits_of_a_shrink() {
    use kcore::aspace::Access;
    use kcore::pagetable::Perms;
    let mut w = world();
    let kernel = PageTable::new(&mut w.mm).unwrap();
    let p2 = new_process(&mut w.mm, &kernel, 2);
    ksys::put_process(&mut w.us.procs, 2, p2);
    let (src, sh) = w.source(4, 7);
    let _ = src;
    let (pv, vh) = w.pager_vmo(5, 4);
    w.vmos.set_resizable(pv);
    w.supply(vh, 0, 4 * 4096, sh, 0).unwrap();
    let user_rw = Perms {
        user: true,
        ..Perms::RW
    };
    // process 1 maps the pager's VMO and stores to pages 1 and 2; process 2 maps it and only reads, after (a read of a dirty page maps it writable)
    for (pid, harts) in [(1u64, [1usize, 2]), (2, [3, 4])] {
        let p = w.us.procs.get_mut(&pid).unwrap();
        for h in harts {
            p.aspace.ran_on().note(h);
        }
        let a = p.aspace.held_mut();
        a.map_region(&mut w.vmos, 0x50_0000, 4, pv, 0, user_rw)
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
    let buf = w.vmos.create(&mut w.jobs, 1);
    {
        let a = w.us.procs.get_mut(&1).unwrap().aspace.held_mut();
        a.map_region(&mut w.vmos, 0x40_0000, 1, buf, 0, user_rw)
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
        &mut w.us,
        &mut kcore::vmofam::Single::new(&mut w.mm, &mut w.vmos, &mut w.jobs),
    );
    assert_eq!(
        w.requests(),
        vec![[5, 4096, 8192, abi::pager::WRITEBACK, 0]],
        "one notice, for the run the store made"
    );
    pager_send_notices(
        &mut w.us,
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
    let mut got = [0u8; 16];
    w.vmos.read(&mut w.mm, buf, 0, &mut got).unwrap();
    let words: Vec<u64> = got
        .chunks(8)
        .map(|c| u64::from_le_bytes(c.try_into().unwrap()))
        .collect();
    assert_eq!(words, vec![4096, 8192]);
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
        w.writeback_begin([w.pager, vh, 0, 5 * 4096, 0, 0]),
        Err(Status::InvalidArgs),
        "past the end"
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
    w.us.procs
        .get_mut(&1)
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
    // a shrink to two pages: the thread waiting for page 3 (a pager's page that cannot be supplied now) ends with a status
    let (_, vh2) = w.pager_vmo(6, 4);
    let id2 = w.vmos.create_pager_in(&mut w.jobs, 4, JobId::ROOT, 1, 6);
    w.vmos.set_resizable(id2);
    w.begin(9, id2, 3).unwrap();
    assert_eq!(w.requests().len(), 1);
    w.vmos.set_size(&mut w.mm, &mut w.jobs, id2, 2).unwrap();
    pager_shrunk(&mut w.us, mem!(w), id2);
    assert_eq!(w.woken(), vec![9]);
    assert_eq!(pager_wait_end(&mut w.us, 9), Some(Err(Status::InvalidArgs)));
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
    // (past the VMO's end is INVALID_ARGS whatever the size)
    assert_eq!(
        pager_writeback_done(
            &mut w.us,
            mem!(w),
            1,
            [pg, vh, 4096, (cap + 2) * 4096, 0, 0]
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
            let mut one = ksys::Spaces::one(&self.us.procs, v.owner);
            assert_eq!(
                one.pids(),
                vec![v.owner],
                "a visit holds its owner's space alone"
            );
            ksys::walks::walk_visit(
                (&self.us.procs, &mut one),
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
            ksys::put_process(&mut w.us.procs, pid, p);
        }
    }
    let user_rw = Perms {
        user: true,
        ..Perms::RW
    };
    for pid in [1u64, 2, 3] {
        let a = w.us.procs.get_mut(&pid).unwrap().aspace.held_mut();
        a.map_region(&mut w.vmos, 0x40_0000, pages, vmo, 0, user_rw)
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
        &w.us,
        &mut kcore::vmofam::Single::new(&mut w.mm, &mut w.vmos, &mut w.jobs),
        1,
        [w.pager, vh, 0, 2 * 4096, sh, 0],
        &mut call,
    )
    .unwrap();
    // the fence: a fault on the source (any access) is held off, and a call that would change it answers RETRY
    // (through a mapping made now: the pages already mapped are the walk's to take away)
    let a = w.us.procs.get_mut(&2).unwrap().aspace.held_mut();
    let user_r = kcore::pagetable::Perms {
        user: true,
        ..kcore::pagetable::Perms::R
    };
    a.map_region(&mut w.vmos, 0x60_0000, 2, src, 0, user_r)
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
    pager_supply_finish(
        &mut w.us,
        &mut kcore::vmofam::Single::new(&mut w.mm, &mut w.vmos, &mut w.jobs),
        &call,
    )
    .unwrap();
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
        &w.us,
        &mut kcore::vmofam::Single::new(&mut w.mm, &mut w.vmos, &mut w.jobs),
        1,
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
        Err(Status::Retry),
        "a done while the begin's walk runs"
    );
    assert_eq!(
        w.writeback_begin([w.pager, vh, 0, 2 * 4096, 0, 0]),
        Err(Status::Retry)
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

/// KSC4, ORG1: the pagers whose request channel lost its reader are found when the registry's count of destroyed peers says some died (`dead_peers_take`), not
/// by a look at every pager at every call. After every step of a random run of creating pagers, closing a channel's user end, destroying a pager and
/// reaping, a pager the scan (`closed_pagers_scan`) finds is a death the count has not given up yet: it is never 0 while the scan finds one.
#[test]
fn the_count_of_dead_pager_channels_misses_none_after_random_operations() {
    let mut w = world();
    // (pager ids count from 1 in creation order: the vector's index plus one)
    let mut made = vec![(w.pager, w.chan)];
    let mut open = vec![true];
    let mut gone = vec![false];
    let mut seed = 0x9E37_79B9_7F4A_7C15_u64;
    let mut reaped = 0;
    for step in 0..600 {
        seed = seed
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        let pick = (seed >> 40) as usize;
        match (seed >> 33) % 5 {
            0 if made.len() < 28 => {
                let r = pager_create(&mut w.us, &mut w.jobs, 1, [0; 6]).unwrap();
                made.push(r);
                open.push(true);
                gone.push(false);
            }
            1 | 2 => {
                let i = pick % made.len();
                if open[i] {
                    let p = w.us.procs.get_mut(&1).unwrap();
                    p.handles
                        .held_mut()
                        .close(
                            &mut kcore::ipc::Kobjs::new(&mut w.us.reg, &mut w.us.sec),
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
                    assert_eq!(b[0].id, i as u64 + 1);
                    gone[i] = true;
                }
            }
            _ => {
                let want = closed_pagers_scan(&w.us);
                reaped += want.len();
                reap_closed_channels(
                    &mut w.us,
                    &mut kcore::vmofam::Single::new(&mut w.mm, &mut w.vmos, &mut w.jobs),
                );
                for p in want {
                    assert!(!w.us.pagers.exists(p), "step {step}: pager {p} was reaped");
                }
                assert!(closed_pagers_scan(&w.us).is_empty());
            }
        }
        if !closed_pagers_scan(&w.us).is_empty() {
            assert_ne!(
                w.us.objs()
                    .shared()
                    .dead_peers_pending(kcore::object::CLOSE_PAGER),
                0,
                "step {step}: a dead channel and the count says nothing"
            );
        }
    }
    assert!(reaped > 3, "the run reaped some pagers ({reaped})");
}

/// OSP4 part 2 (charge-then-publish): a pager's death undoes a swap area's I/O in a memory section (`kcore::swap::die`, which keeps the family,
/// the ledger's gate and `FRAME`), and every caller of it then takes objects (the kernel's end of the pager's channel, the next dead pager's channel, the
/// next area's). The section ends inside it, before them. The negative control: an object taken with the section left open panics in the host's
/// order oracle.
#[test]
fn a_dead_pager_s_section_ends_before_its_channel_is_closed() {
    use kcore::vmofam::MemAccess;
    let mut w = world();
    let (vmo, _) = w.pager_vmo(1, 4);
    w.begin(10, vmo, 0).unwrap();
    // (the kernel's end, read through the pager's object before any section: OSP5 item 4)
    let end = pager_end(&w.us, 1).unwrap();
    {
        // (the control: a section that reached the family and the ledger, left open, makes the close of the kernel's end panic)
        let mut mem = kcore::vmofam::Single::new(&mut w.mm, &mut w.vmos, &mut w.jobs);
        let _ = mem.fam(vmo).vmos.still_needed(PagerNeed {
            pager: 1,
            vmo,
            page: 0,
        });
        mem.jobs();
        let ksys::UserState {
            reg, sec, ktable, ..
        } = &mut w.us;
        let objs = &mut kcore::ipc::Kobjs::new(reg, sec);
        let bad = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            ipc::channel_peer_closed(objs, ktable, end)
        }));
        assert!(bad.is_err(), "an object taken under an open section panics");
        mem.end();
    }
    // (the same section left open by an earlier step: the death ends it before the channel goes)
    let mut mem = kcore::vmofam::Single::new(&mut w.mm, &mut w.vmos, &mut w.jobs);
    let _ = mem.fam(vmo).vmos.still_needed(PagerNeed {
        pager: 1,
        vmo,
        page: 0,
    });
    mem.jobs();
    // (the body the object's destruction hands over: its id and its end, OSP5 item 4)
    pager_destroyed(&mut w.us, &mut mem, ipc::PagerObj { id: 1, end });
    drop(mem);
    assert_eq!(w.woken(), vec![10]);
    assert!(w.us.ktable.get(end).is_err(), "the kernel's end is closed");
}
