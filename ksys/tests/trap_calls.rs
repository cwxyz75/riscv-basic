//! STR4: the dirty trap's calls on the host: `pager_grant` of a pager's VMO (a file VMO with the dirty trap, STR22: one leaf a step, the bytes granted, the leaf charged to the VMO's job), `pager_revoke`'s range form,
//! `pager_writeback_fail` (in-transit pages dirty again, the waits for a grant of them ended), and the grant wait of a store or write (`GRANT_KEY + page`, ended by the grant of that page).
//!
//! Mutation check: make `pager_writeback_fail_in` end no waits (return an `Ending` over an empty range): `writeback_fail_ends_the_grant_waits_of_the_pages` fails.
use abi::rights::Rights;
use abi::status::Status;
use abi::Handle;
use kcore::aspace::{AddressSpace, FileAt, PagerNeed, Put, VmoError, Vmos};
use kcore::frame::FrameDb;
use kcore::ipc::{self, Quota};
use kcore::job::{JobId, Jobs};
use kcore::object::ObjId;
use kcore::pager::{WaitNode, GRANT_KEY};
use kcore::pagetable::PageTable;
use kcore::Mm;
use ksys::pager::*;
use ksys::{Process, UserState};

mod common;
use common::FakeMem;

const PAGE: u64 = 4096;

struct W {
    mm: Mm<FakeMem>,
    vmos: Vmos,
    jobs: Jobs,
    us: UserState,
    pager: u64,
    pobj: ObjId,
    env: HostEnv,
    nodes: Vec<(u64, Box<WaitNode>)>,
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

fn world() -> W {
    let mut mm = Mm {
        db: FrameDb::new(3000, 400),
        mem: FakeMem::default(),
    };
    let kernel = PageTable::new(&mut mm).unwrap();
    let mut us = UserState::new();
    ksys::put_process(&us.shared.procs, 1, new_process(&mut mm, &kernel, 1));
    let mut jobs = Jobs::new();
    let (pager, _chan) = pager_create(&mut us, &mut jobs, 1, [0; 6]).unwrap();
    let (_pid, pobj) = {
        let p = us.shared.procs.get(&1).unwrap();
        ipc::pager_ref_of(&us.shared.reg, &p.handles, Handle(pager), Rights::NONE).unwrap()
    };
    let env = HostEnv::new(&us, &jobs);
    W {
        mm,
        vmos: Vmos::new(),
        jobs,
        us,
        pager,
        pobj,
        env,
        nodes: Vec::new(),
    }
}

impl W {
    fn vmo_handle(&mut self, id: u64, rights: Rights) -> u64 {
        let vr = self.vmos.vr(id);
        let p = self.us.shared.procs.get(&1).unwrap();
        ipc::vmo_object_create_with(
            &mut kcore::ipc::Kobjs::new(&self.us.shared.reg, &mut self.us.sec),
            p.handles.held_mut(),
            vr,
            rights,
            &mut Quota::new(&mut self.jobs, kcore::job::Payer::unpoliced(JobId::ROOT)),
        )
        .unwrap()
        .0
    }

    fn call<R>(
        &mut self,
        f: impl FnOnce(Caller<'_>, &mut dyn kcore::vmofam::MemAccess<FakeMem>) -> R,
    ) -> R {
        let caller = Caller::of(&self.us, 1).unwrap();
        let mut mem = kcore::vmofam::Single::new(&mut self.mm, &mut self.vmos, &mut self.jobs);
        f(caller, &mut mem)
    }

    /// One section of a stream write of `n` bytes (`more` of the whole write after them) as the kernel runs it.
    fn write(
        &mut self,
        id: u64,
        off: Option<u64>,
        n: usize,
        more: u64,
        at: &mut FileAt,
    ) -> Result<Option<(usize, u64)>, VmoError> {
        let data = vec![0x5a; n];
        self.vmos.file_write_step(
            &mut self.mm,
            &mut self.jobs,
            id,
            Put {
                off,
                data: &data,
                now: 3,
                more,
            },
            at,
        )
    }

    /// The write's wait for a grant as `pager_wait_grant` begins it: the node linked in the pager's hold under the key `GRANT_KEY + page`, then the flush. `Ok(true)`: linked and waiting;
    /// `Ok(false)`: the limit moved already; `Err`: the pager is gone.
    fn wait_for_grant(
        &mut self,
        tid: u64,
        id: u64,
        (from, to): (u64, u64),
    ) -> Result<bool, Status> {
        let vmo = self.vmos.vr(id);
        let page = from / PAGE;
        let pages = u32::try_from((to - from).div_ceil(PAGE).max(1)).unwrap();
        let mut mem = kcore::vmofam::Single::new(&mut self.mm, &mut self.vmos, &mut self.jobs);
        let (pager, obj) = grant_object(&mut mem, vmo).ok_or(Status::PeerClosed)?;
        let need = PagerNeed {
            pager,
            vmo,
            page,
            pages,
        };
        let mut node = Box::new(WaitNode::new(tid, vmo, GRANT_KEY + page));
        node.set_run(pages);
        match grant_wait_begin(&self.env, &mut mem, &node, need, obj) {
            Begin::Linked => {}
            Begin::Present => return Ok(false),
            Begin::Failed(s) => return Err(s),
            Begin::Closed => return Err(Status::BadState),
        }
        pager_flush(&mut self.env, &mut mem, obj);
        drop(mem);
        self.nodes.push((tid, node));
        Ok(true)
    }

    fn result_of(&self, tid: u64) -> Option<kcore::pager::Outcome> {
        self.nodes
            .iter()
            .find(|(t, _)| *t == tid)
            .and_then(|(_, n)| n.result())
    }
}

impl W {
    /// A trapped file VMO of `pages` pages made over this world's pager: its store id and a handle with every right.
    fn trapped(&mut self, pages: u64) -> (u64, u64) {
        self.trapped_in(JobId::ROOT, pages)
    }
    fn trapped_in(&mut self, job: JobId, pages: u64) -> (u64, u64) {
        let pobj = self.pobj;
        let pid = {
            let p = self.us.shared.procs.get(&1).unwrap();
            ipc::pager_ref_of(
                &self.us.shared.reg,
                &p.handles,
                Handle(self.pager),
                Rights::NONE,
            )
            .unwrap()
            .0
        };
        self.vmos.reserve_one().unwrap();
        let uids = self.vmos.host_uids(1);
        let id = self
            .vmos
            .create_pager_file_in(
                &mut self.jobs,
                job,
                (pid, Some(pobj)),
                KEYV,
                (pages * PAGE, 3),
                uids,
                0,
            )
            .unwrap()
            .id;
        (id, self.vmo_handle(id, Rights::VMO))
    }
    /// Page `page` of the file is supplied and written by the server's own handle: dirty.
    fn dirty(&mut self, id: u64, page: u64) {
        let src = self.vmos.create(&mut self.jobs, 1).id;
        self.vmos
            .write(&mut self.mm, &mut self.jobs, src, 0, &[1; 4096])
            .unwrap();
        self.vmos
            .supply(&mut self.mm, &mut self.jobs, id, page, 1, src, 0)
            .unwrap();
        let mut at = FileAt::NEW;
        self.write(id, Some(page * PAGE), 8, 0, &mut at).unwrap();
    }
    fn revoke_range(&mut self, vh: u64, offset: u64, length: u64) -> Result<u64, Status> {
        let a = [self.pager, vh, offset, length, 0, 0];
        self.call(|c, m| pager_revoke_in(c, m, a))
    }
    fn grant_step(&mut self, vh: u64, offset: u64, length: u64) -> Result<(u64, bool), Status> {
        let a = [self.pager, vh, offset, length, 0, 0];
        let (n, e, stepped) = self.call(|c, m| pager_grant_in(c, m, a))?;
        assert_eq!(
            e.first,
            GRANT_KEY + offset / PAGE,
            "the waits ended are those of the step's pages"
        );
        assert_eq!(e.end, e.first + n / PAGE);
        end_waits(&mut self.env, &e);
        Ok((n, stepped))
    }
    fn wb_fail(&mut self, vh: u64, offset: u64, length: u64) -> Result<u64, Status> {
        let a = [self.pager, vh, offset, length, 0, 0];
        let (n, e) = self.call(|c, m| pager_writeback_fail_in(c, m, a))?;
        end_waits(&mut self.env, &e);
        Ok(n)
    }
    /// A grant wait of a page of trapped VMO `id`, as a store's: `Ok(true)` linked, `Ok(false)` nothing to wait for.
    fn wait_page(&mut self, tid: u64, id: u64, page: u64) -> Result<bool, Status> {
        self.wait_for_grant(tid, id, (page * PAGE, (page + 1) * PAGE))
    }
}

const KEYV: u64 = 0x61;

#[test]
fn a_grant_of_a_trapped_file_is_one_leaf_a_step_and_answers_the_bytes() {
    let mut w = world();
    let (id, vh) = w.trapped(300);
    // pages 10 .. 200: the first step ends at the leaf's end (page 64)
    assert_eq!(
        w.grant_step(vh, 10 * PAGE, 190 * PAGE),
        Ok((54 * PAGE, true))
    );
    assert_eq!(
        w.grant_step(vh, 64 * PAGE, 136 * PAGE),
        Ok((64 * PAGE, true))
    );
    assert_eq!(
        w.grant_step(vh, 128 * PAGE, 72 * PAGE),
        Ok((64 * PAGE, true))
    );
    assert_eq!(w.grant_step(vh, 192 * PAGE, 8 * PAGE), Ok((8 * PAGE, true)));
    assert_eq!(w.vmos.granted_pages(id), 190);
}

#[test]
fn a_page_granted_twice_holds_one_grant() {
    let mut w = world();
    let (id, vh) = w.trapped(4);
    w.grant_step(vh, 0, PAGE).unwrap();
    assert_eq!(w.vmos.granted_pages(id), 1);
    w.grant_step(vh, 0, PAGE).unwrap();
    assert_eq!(
        w.vmos.granted_pages(id),
        1,
        "the bit is a bit: granted twice is granted"
    );
}

#[test]
fn the_grant_ends_the_wait_of_its_page_and_only_its_page() {
    let mut w = world();
    let (id, vh) = w.trapped(8);
    assert_eq!(w.wait_page(10, id, 2), Ok(true));
    assert_eq!(w.wait_page(11, id, 5), Ok(true));
    w.grant_step(vh, 2 * PAGE, PAGE).unwrap();
    assert_eq!(w.result_of(10), Some(Ok(())));
    assert_eq!(w.result_of(11), None, "page 5 is still asked for");
    assert_eq!(
        w.wait_page(12, id, 2),
        Ok(false),
        "a page that is granted needs no wait"
    );
    w.grant_step(vh, 5 * PAGE, PAGE).unwrap();
    assert_eq!(w.result_of(11), Some(Ok(())));
}

#[test]
fn writeback_fail_ends_the_grant_waits_of_the_pages() {
    let mut w = world();
    let (id, vh) = w.trapped(8);
    // page 3 is dirty and in transit; a writer to it waits for a (new) grant
    w.dirty(id, 3);
    assert_eq!(w.vmos.writeback_begin(id, 0, 8), Ok(1));
    assert_eq!(w.wait_page(10, id, 3), Ok(true));
    // a writer to a clean page in the same window still needs its grant: the failure does not end its wait
    assert_eq!(w.wait_page(12, id, 6), Ok(true));
    assert_eq!(w.wb_fail(vh, 0, 8 * PAGE), Ok(1));
    assert_eq!(
        w.result_of(12),
        None,
        "a page that did not become dirty is still asked for"
    );
    assert_eq!(
        w.result_of(10),
        Some(Ok(())),
        "the page is dirty again: the writer looks again and needs none"
    );
    assert_eq!(w.wait_page(11, id, 3), Ok(false));
    assert_eq!(
        w.wb_fail(vh, 0, 8 * PAGE),
        Ok(0),
        "nothing is in transit now"
    );
}

#[test]
fn the_revoke_of_a_trapped_file_reads_a_length_and_answers_the_bytes_taken_back() {
    let mut w = world();
    let (id, vh) = w.trapped(300);
    w.grant_step(vh, 0, 64 * PAGE).unwrap();
    assert_eq!(w.revoke_range(vh, 0, 100 * PAGE), Ok(64 * PAGE));
    assert_eq!(w.vmos.granted_pages(id), 0);
    // refusals: not whole pages, empty, past the user limit, more than a range call allows
    assert_eq!(w.revoke_range(vh, 1, PAGE), Err(Status::InvalidArgs));
    assert_eq!(w.revoke_range(vh, 0, 0), Err(Status::InvalidArgs));
    assert_eq!(w.revoke_range(vh, 0, PAGE + 1), Err(Status::InvalidArgs));
    assert_eq!(
        w.revoke_range(vh, abi::user::TOP, PAGE),
        Err(Status::InvalidArgs)
    );
    assert_eq!(
        w.revoke_range(vh, 0, (abi::limits::MAX_PAGER_RANGE_PAGES + 1) * PAGE),
        Err(Status::TooBig)
    );
}

/// T394 (ABI 38.0): `pager_revoke`'s word 4 is the flags word. `REVOKE_IDLE` makes the revoke idle-only: a file with a stream-write call that has asked for leave answers `SHOULD_WAIT` and keeps its grants; once the call has
/// ended the same revoke takes them. Any other bit is INVALID_ARGS.
#[test]
fn the_idle_only_flag_of_pager_revoke_answers_should_wait_while_a_call_has_asked_and_other_bits_are_refused(
) {
    let mut w = world();
    let (id, vh) = w.trapped(300);
    w.grant_step(vh, 0, 8 * PAGE).unwrap();
    let idle = |w: &mut W, vh: u64| {
        let a = [w.pager, vh, 0, 100 * PAGE, abi::pager::REVOKE_IDLE, 0];
        w.call(|c, m| pager_revoke_in(c, m, a))
    };
    assert!(w.vmos.ask_begin(id));
    assert_eq!(idle(&mut w, vh), Err(Status::ShouldWait));
    assert_eq!(w.vmos.granted_pages(id), 8, "a busy answer takes nothing");
    assert!(w.vmos.ask_end(id), "the call that ends owes the notice");
    assert_eq!(idle(&mut w, vh), Ok(8 * PAGE));
    assert_eq!(w.vmos.granted_pages(id), 0);
    for bad in [2u64, 3, 1 << 63] {
        let a = [w.pager, vh, 0, PAGE, bad, 0];
        assert_eq!(
            w.call(|c, m| pager_revoke_in(c, m, a)),
            Err(Status::InvalidArgs),
            "word 4 = {bad}"
        );
    }
}

#[test]
fn another_pager_s_trapped_file_is_refused() {
    let mut w = world();
    let (_id, vh) = w.trapped(4);
    // a second pager of the same process
    let (other, _chan) = {
        let mut jobs = std::mem::take(&mut w.jobs);
        let r = pager_create(&mut w.us, &mut jobs, 1, [0; 6]).unwrap();
        w.jobs = jobs;
        r
    };
    let a = [other, vh, 0, PAGE, 0, 0];
    assert!(matches!(
        w.call(|c, m| pager_grant_in(c, m, a)),
        Err(Status::AccessDenied)
    ));
    assert_eq!(
        w.call(|c, m| pager_revoke_in(c, m, [other, vh, 0, PAGE, 0, 0])),
        Err(Status::AccessDenied)
    );
    assert_eq!(
        w.call(|c, m| pager_writeback_fail_in(c, m, [other, vh, 0, PAGE, 0, 0]))
            .err(),
        Some(Status::AccessDenied)
    );
}

#[test]
fn a_grant_with_no_quota_for_its_leaf_is_refused_and_grants_nothing() {
    let mut w = world();
    let job = w
        .jobs
        .create(JobId::ROOT, kcore::job::Limits::UNLIMITED)
        .unwrap();
    let (id, vh) = w.trapped_in(job, 300);
    let held = w
        .jobs
        .usage(job)
        .unwrap()
        .get(kcore::job::Resource::KernelBytes);
    w.jobs
        .set_limits(
            job,
            kcore::job::Limits {
                kernel_bytes: held.max(1),
                ..kcore::job::Limits::UNLIMITED
            },
        )
        .unwrap();
    assert_eq!(w.grant_step(vh, 0, PAGE), Err(Status::Quota));
    assert_eq!(
        w.vmos.granted_pages(id),
        0,
        "a refusal grants nothing and leaves no leaf"
    );
}

#[test]
fn a_grant_of_more_pages_than_a_range_call_allows_is_too_big() {
    let mut w = world();
    let (id, vh) = w.trapped(4);
    let a = [
        w.pager,
        vh,
        0,
        (abi::limits::MAX_PAGER_RANGE_PAGES + 1) * PAGE,
        0,
        0,
    ];
    assert!(matches!(
        w.call(|c, m| pager_grant_in(c, m, a)),
        Err(Status::TooBig)
    ));
    assert_eq!(w.vmos.granted_pages(id), 0, "nothing was granted");
}
