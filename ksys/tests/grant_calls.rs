//! STR2: the grant calls on the host (KERNEL-V1-SPEC amendment of 2026-12-20, item 5): `pager_attach_grants`, `pager_grant`, `pager_revoke` and `pager_fail_grant`, with the wait of a
//! stream write as the kernel makes it (`grant_wait_begin`, then the flush) over a file VMO whose growth a pager allows. The write itself is the store's own section (`file_write_step`), which
//! answers `NeedGrant` with the range to ask for.
//!
//! * a write inside the limit sends nothing; one past it sends **exactly one** request, `[limit, end of the whole write)`, however many writers wait for that page;
//! * a partial grant ends the wait short, and the second request is for the rest only;
//! * `pager_fail_grant` ends the waits of its range with the status (NO_SPACE), and the write then takes the bytes the limit holds, or answers the status if none;
//! * the death of the pager ends the wait with PEER_CLOSED;
//! * a revoke returns the unused grant and a grant above what is left is refused (never a gap);
//! * the arguments: the handles, whole pages, the pager that owns the file, a swap area.
//!
//! Mutation check: key the grant wait by the bare page (not `GRANT_KEY + page`) and a wait for a page of the same number swallows the grant's request (`kcore/tests/pager_index.rs` too).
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
    chan: u64,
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

/// A write of a client of the file's server (STR20: a stream made from a File): the grants bind it.
fn client() -> FileAt {
    let mut at = FileAt::NEW;
    at.set_view(true);
    at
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
        chan,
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

    /// A resizable file VMO of `pages` pages with content size `content` (no pager named yet): its store id and a handle with every right.
    fn file(&mut self, pages: u64, content: u64) -> (u64, u64) {
        let id = self.vmos.create(&mut self.jobs, pages).id;
        self.vmos.set_resizable(id);
        let mut at = FileAt::NEW;
        while !self
            .vmos
            .set_content_size_step(&mut self.mm, &mut self.jobs, id, content, 1, &mut at)
            .unwrap()
        {}
        (id, self.vmo_handle(id, Rights::VMO))
    }

    fn call<R>(
        &mut self,
        f: impl FnOnce(Caller<'_>, &mut dyn kcore::vmofam::MemAccess<FakeMem>) -> R,
    ) -> R {
        let caller = Caller::of(&self.us, 1).unwrap();
        let mut mem = kcore::vmofam::Single::new(&mut self.mm, &mut self.vmos, &mut self.jobs);
        f(caller, &mut mem)
    }

    fn attach(&mut self, vh: u64, key: u64) -> Result<(), Status> {
        let a = [self.pager, vh, key, 0, 0, 0];
        self.call(|c, m| pager_attach_grants_in(c, m, a))
    }

    fn grant(&mut self, vh: u64, offset: u64, length: u64) -> Result<u64, Status> {
        let a = [self.pager, vh, offset, length, 0, 0];
        let (limit, e, _) = self.call(|c, m| pager_grant_in(c, m, a))?;
        end_waits(&mut self.env, &e);
        Ok(limit)
    }

    /// `pager_revoke(offset, length)`: the bytes taken back (STR18: item 10, one meaning for every file).
    fn revoke(&mut self, vh: u64, offset: u64, length: u64) -> Result<u64, Status> {
        let a = [self.pager, vh, offset, length, 0, 0];
        self.call(|c, m| pager_revoke_in(c, m, a))
    }

    fn fail(
        &mut self,
        vh: u64,
        offset: u64,
        length: u64,
        status: Status,
        kind: u64,
    ) -> Result<(), Status> {
        pager_fail(
            &mut self.us,
            &mut kcore::vmofam::Single::new(&mut self.mm, &mut self.vmos, &mut self.jobs),
            &mut self.env,
            1,
            [
                self.pager,
                vh,
                offset,
                length,
                status.code() as i64 as u64,
                kind,
            ],
        )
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
    fn wait_for_grant(&mut self, tid: u64, id: u64, range: (u64, u64)) -> Result<bool, Status> {
        self.wait_for_grant_as(tid, id, range, false)
    }

    /// As [`W::wait_for_grant`], the wait of a fault (`fault`: the fifth word of its request is 1) or of a call.
    fn wait_for_grant_as(
        &mut self,
        tid: u64,
        id: u64,
        (from, to): (u64, u64),
        fault: bool,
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
        node.set_fault(fault);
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

    fn vmos_ref(&self, id: u64) -> kcore::aspace::VmoRef {
        self.vmos.vr(id)
    }

    fn limit(&self, id: u64) -> u64 {
        self.vmos.file_limit(id).unwrap()
    }
}

const KEY: u64 = 0x51;
const GRANT: u64 = abi::pager::GRANT;

fn granted_file(w: &mut W, pages: u64, content: u64) -> (u64, u64) {
    let (id, vh) = w.file(pages, content);
    w.attach(vh, KEY).unwrap();
    (id, vh)
}

#[test]
fn a_write_inside_the_limit_sends_nothing_and_one_past_it_sends_exactly_one_request() {
    let mut w = world();
    let (id, vh) = granted_file(&mut w, 16, 100);
    assert_eq!(w.limit(id), PAGE);
    // (inside the limit: no wait, no message)
    let mut at = client();
    assert_eq!(w.write(id, None, 900, 0, &mut at), Ok(Some((900, 100))));
    assert_eq!(
        w.requests(),
        Vec::<[u64; 5]>::new(),
        "a write inside the limit sends nothing"
    );
    // (a thousand small appends inside one grant: still nothing)
    for _ in 0..3 {
        let mut at = client();
        assert!(w.write(id, None, 10, 0, &mut at).unwrap().is_some());
    }
    assert!(w.requests().is_empty());
    // (past it: an append of 5000 with 3000 of the call to come asks once for [limit, end of the whole write))
    let mut at = client();
    assert_eq!(
        w.write(id, None, 5000, 3000, &mut at),
        Err(VmoError::NeedGrant)
    );
    let need = at.grant_need();
    assert_eq!(need, (PAGE, (1030u64 + 5000 + 3000).div_ceil(PAGE) * PAGE));
    assert_eq!(w.wait_for_grant(10, id, need), Ok(true));
    // (a second writer wants the same page: no second request)
    let mut at2 = client();
    assert_eq!(
        w.write(id, Some(4090), 100, 0, &mut at2),
        Err(VmoError::NeedGrant)
    );
    assert_eq!(w.wait_for_grant(11, id, at2.grant_need()), Ok(true));
    assert_eq!(
        w.requests(),
        vec![[KEY, PAGE, 9030u64.div_ceil(PAGE) * PAGE - PAGE, GRANT, 0]],
        "exactly one request: the page's key, the limit, the pages from it to the end of the whole write"
    );
    // (the grant covers it: both wait no more, and the writes go through)
    assert_eq!(
        w.grant(vh, PAGE, 3 * PAGE),
        Ok(3 * PAGE),
        "the bytes granted"
    );
    assert_eq!(w.limit(id), 4 * PAGE);
    assert_eq!(w.result_of(10), Some(Ok(())));
    assert_eq!(w.result_of(11), Some(Ok(())));
    assert_eq!(
        w.write(id, None, 5000, 3000, &mut at),
        Ok(Some((5000, 1030)))
    );
    assert_eq!(
        w.write(id, Some(4090), 100, 0, &mut at2),
        Ok(Some((100, 4090)))
    );
    assert_eq!(
        pager_leftovers(&mut w.env).0,
        0,
        "an ended wait has left the index"
    );
}

#[test]
fn a_partial_grant_ends_the_wait_short_and_the_second_request_is_for_the_rest() {
    let mut w = world();
    let (id, vh) = granted_file(&mut w, 16, 0);
    assert_eq!(w.limit(id), 0);
    let mut at = client();
    assert_eq!(
        w.write(id, None, 3 * PAGE as usize, 0, &mut at),
        Err(VmoError::NeedGrant)
    );
    assert_eq!(at.grant_need(), (0, 3 * PAGE));
    w.wait_for_grant(10, id, at.grant_need()).unwrap();
    assert_eq!(w.requests(), vec![[KEY, 0, 3 * PAGE, GRANT, 0]]);
    // (one page of the three is granted: the wait ends, the limit is short of the write's end)
    assert_eq!(w.grant(vh, 0, PAGE), Ok(PAGE));
    assert_eq!(w.result_of(10), Some(Ok(())));
    assert_eq!(
        w.write(id, None, 3 * PAGE as usize, 0, &mut at),
        Err(VmoError::NeedGrant)
    );
    assert_eq!(at.grant_need(), (PAGE, 3 * PAGE));
    w.wait_for_grant(11, id, at.grant_need()).unwrap();
    assert_eq!(
        w.requests(),
        vec![[KEY, PAGE, 2 * PAGE, GRANT, 0]],
        "the second request is for the rest only"
    );
    // (a grant the writer's own wait does not cover ends nobody: the key is the first missing page)
    assert_eq!(w.grant(vh, PAGE, PAGE), Ok(PAGE));
    assert_eq!(w.limit(id), 2 * PAGE);
    assert_eq!(w.result_of(11), Some(Ok(())));
}

#[test]
fn a_failed_grant_ends_the_write_with_the_bytes_already_granted_or_the_status() {
    let mut w = world();
    let (id, vh) = granted_file(&mut w, 16, 0);
    assert_eq!(w.grant(vh, 0, 2 * PAGE), Ok(2 * PAGE));
    // (a write of 5 pages from 0: the limit is 2 pages)
    let mut at = client();
    assert_eq!(
        w.write(id, None, 5 * PAGE as usize, 0, &mut at),
        Err(VmoError::NeedGrant)
    );
    w.wait_for_grant(10, id, at.grant_need()).unwrap();
    assert_eq!(w.requests(), vec![[KEY, 2 * PAGE, 3 * PAGE, GRANT, 0]]);
    // (a failure of a READ kind does not touch it, a bad kind is refused, the GRANT kind ends it)
    assert_eq!(
        w.fail(vh, 2 * PAGE, 3 * PAGE, Status::Quota, abi::pager::READ),
        Err(Status::InvalidArgs)
    );
    assert_eq!(
        w.fail(vh, 2 * PAGE, 3 * PAGE, Status::Quota, 9),
        Err(Status::InvalidArgs)
    );
    assert_eq!(w.result_of(10), None);
    assert_eq!(w.fail(vh, 2 * PAGE, 3 * PAGE, Status::Quota, GRANT), Ok(()));
    assert_eq!(w.result_of(10), Some(Err(Status::Quota)));
    // (the write then takes what the limit holds, and is short)
    at.deny_grant();
    assert_eq!(
        w.write(id, None, 5 * PAGE as usize, 0, &mut at),
        Ok(Some((2 * PAGE as usize, 0)))
    );
    // (with none granted at all, the next one has no byte to write: the status is the call's)
    let mut at = client();
    at.deny_grant();
    assert_eq!(w.write(id, None, 100, 0, &mut at), Err(VmoError::NeedGrant));
}

/// STR10 (ABI 35.1): a server tells a full volume (`NoSpace`) from its own budget of unwritten data (`Budget`) and from a limit (`Quota`): `pager_fail_grant` takes both,
/// and the waiting write ends with the very status, so the library can give ENOSPC, ENOBUFS and EDQUOT.
#[test]
fn a_failed_grant_may_say_no_space_or_budget() {
    for (n, status) in [(10u64, Status::NoSpace), (11, Status::Budget)] {
        let mut w = world();
        let (id, vh) = granted_file(&mut w, 16, 0);
        let mut at = client();
        assert_eq!(
            w.write(id, None, PAGE as usize, 0, &mut at),
            Err(VmoError::NeedGrant)
        );
        w.wait_for_grant(n, id, at.grant_need()).unwrap();
        assert_eq!(w.fail(vh, 0, PAGE, status, GRANT), Ok(()));
        assert_eq!(w.result_of(n), Some(Err(status)));
    }
    // (the codes are the ones the library maps)
    assert_eq!(Status::from_code(-19), Some(Status::NoSpace));
    assert_eq!(Status::from_code(-20), Some(Status::Budget));
    assert_eq!(Status::from_code(-21), None);
}

/// STR10, B3 (the owner's decision of 2026-12-22): the server's refusal for its budget ends the **calls** that wait for a page, and a **fault** that waits for it (one the call joined, or the reverse)
/// stays: its page is asked for again as a fault's (the fifth word 1), and the grant that answers that ends it as if nothing had happened.
#[test]
fn a_budget_refusal_ends_the_call_that_joined_a_fault_and_the_fault_is_asked_again_and_granted() {
    let mut w = world();
    let (id, vh) = granted_file(&mut w, 16, 0);
    let mut at = client();
    assert_eq!(
        w.write(id, None, PAGE as usize, 0, &mut at),
        Err(VmoError::NeedGrant)
    );
    // (a fault waits for the page; a stream write joins it: the server sees the fault's request, then one with 0)
    w.wait_for_grant_as(20, id, at.grant_need(), true).unwrap();
    assert_eq!(w.requests(), vec![[KEY, 0, PAGE, GRANT, 1]]);
    w.wait_for_grant_as(21, id, at.grant_need(), false).unwrap();
    assert_eq!(w.requests(), vec![[KEY, 0, PAGE, GRANT, 0]]);
    // (the server refuses it for its budget)
    assert_eq!(w.fail(vh, 0, PAGE, Status::Budget, GRANT), Ok(()));
    assert_eq!(
        w.result_of(21),
        Some(Err(Status::Budget)),
        "the call is ended with the status"
    );
    assert_eq!(w.result_of(20), None, "the fault still waits");
    // (and is asked for again, once, as a fault)
    assert_eq!(w.requests(), vec![[KEY, 0, PAGE, GRANT, 1]]);
    assert!(w.requests().is_empty());
    // (the server grants it: the fault is done)
    assert_eq!(w.grant(vh, 0, PAGE), Ok(PAGE));
    assert_eq!(w.result_of(20), Some(Ok(())));
    assert_eq!(pager_leftovers(&mut w.env).0, 0);
}

/// T394 (round 5, N2): `pager_wait_leave` says whether a waiter that gives up was the last of its key: `Cancelled` while another waiter of the key stays (the entry or a member), `CancelledLast` for the one that leaves
/// the key empty; a wait the server ended is `Ended`.
#[test]
fn a_waiter_that_gives_up_is_cancelled_last_only_when_it_leaves_its_key_empty() {
    let mut w = world();
    let (id, vh) = granted_file(&mut w, 16, 0);
    let mut at = client();
    assert_eq!(
        w.write(id, None, PAGE as usize, 0, &mut at),
        Err(VmoError::NeedGrant)
    );
    for tid in [20, 21, 22] {
        w.wait_for_grant_as(tid, id, at.grant_need(), tid != 22)
            .unwrap();
    }
    let leave = |w: &mut W, tid: u64| {
        let i = w.nodes.iter().position(|(t, _)| *t == tid).unwrap();
        let (_, n) = w.nodes.remove(i);
        pager_wait_leave(&w.env, w.pobj, &n)
    };
    // (the entry leaves with two members behind it; a member leaves with one behind; the last leaves the key empty)
    assert_eq!(leave(&mut w, 20), Leave::Cancelled);
    assert_eq!(leave(&mut w, 22), Leave::Cancelled);
    assert_eq!(leave(&mut w, 21), Leave::CancelledLast);
    // (a wait the server ended)
    assert_eq!(
        w.write(id, None, PAGE as usize, 0, &mut at),
        Err(VmoError::NeedGrant)
    );
    w.wait_for_grant_as(23, id, at.grant_need(), true).unwrap();
    let _ = w.requests();
    assert_eq!(w.grant(vh, 0, PAGE), Ok(PAGE));
    assert!(matches!(leave(&mut w, 23), Leave::Ended(_)));
}

/// A fault is never ended by a refusal for the budget (B-2): a fault alone whose request said fault stays and nothing is asked again; a call that joins that fault's key (the request is written again with
/// word 0) and a fault that joins after it: the refusal ends the call and asks for the page again as a fault's, once; a second refusal, of that request, ends nothing; every other status ends every waiter.
/// (A call that **left** before the refusal, and the full batch, are in `kcore/tests/pager_grant_word.rs`: the interrupt of a wait is not driven at this level.)
#[test]
fn a_fault_is_never_ended_by_a_budget_refusal_and_is_asked_again_only_when_the_last_request_said_call(
) {
    let mut w = world();
    let (id, vh) = granted_file(&mut w, 16, 0);
    let mut at = client();
    assert_eq!(
        w.write(id, None, PAGE as usize, 0, &mut at),
        Err(VmoError::NeedGrant)
    );
    w.wait_for_grant_as(30, id, at.grant_need(), true).unwrap();
    assert_eq!(w.requests().len(), 1);
    assert_eq!(w.fail(vh, 0, PAGE, Status::Budget, GRANT), Ok(()));
    assert_eq!(w.result_of(30), None, "the fault waits on");
    assert!(
        w.requests().is_empty(),
        "nothing is asked again: a server that refuses a fault loops nothing"
    );
    // (fault 30 made the key and still waits; call 31 joins it, so the request is written again with word 0; fault 32 joins after)
    w.wait_for_grant_as(31, id, at.grant_need(), false).unwrap();
    assert_eq!(w.requests(), vec![[KEY, 0, PAGE, GRANT, 0]]);
    w.wait_for_grant_as(32, id, at.grant_need(), true).unwrap();
    assert!(w.requests().is_empty());
    assert_eq!(w.fail(vh, 0, PAGE, Status::Budget, GRANT), Ok(()));
    assert_eq!(w.result_of(31), Some(Err(Status::Budget)));
    assert_eq!(w.result_of(32), None);
    assert_eq!(w.requests(), vec![[KEY, 0, PAGE, GRANT, 1]]);
    // (a second refusal, of the request that said fault, ends nothing)
    assert_eq!(w.fail(vh, 0, PAGE, Status::Budget, GRANT), Ok(()));
    assert_eq!(w.result_of(32), None);
    assert!(w.requests().is_empty());
    // (every other status still ends every waiter, fault or call)
    assert_eq!(w.fail(vh, 0, PAGE, Status::NoSpace, GRANT), Ok(()));
    assert_eq!(w.result_of(32), Some(Err(Status::NoSpace)));
    assert_eq!(w.result_of(30), Some(Err(Status::NoSpace)));
}

#[test]
fn the_death_of_the_pager_ends_the_wait_and_a_later_wait_is_refused() {
    let mut w = world();
    let (id, _vh) = granted_file(&mut w, 4, 0);
    let mut at = client();
    assert_eq!(w.write(id, None, 10, 0, &mut at), Err(VmoError::NeedGrant));
    w.wait_for_grant(10, id, at.grant_need()).unwrap();
    {
        let mut mem = kcore::vmofam::Single::new(&mut w.mm, &mut w.vmos, &mut w.jobs);
        pager_died(&mut w.env, &mut mem, w.pobj);
    }
    assert_eq!(w.result_of(10), Some(Err(Status::PeerClosed)));
    assert_eq!(
        w.wait_for_grant(11, id, at.grant_need()),
        Err(Status::PeerClosed)
    );
    assert_eq!(
        pager_leftovers(&mut w.env).0,
        0,
        "an ended wait has left the index"
    );
}

#[test]
fn a_revoke_returns_the_unused_grant_and_a_grant_leaves_no_gap() {
    let mut w = world();
    let (id, vh) = granted_file(&mut w, 16, 100);
    assert_eq!(
        w.grant(vh, PAGE, 7 * PAGE),
        Ok(7 * PAGE),
        "the bytes granted"
    );
    assert_eq!(w.limit(id), 8 * PAGE);
    assert_eq!(
        w.revoke(vh, 3 * PAGE, 5 * PAGE),
        Ok(5 * PAGE),
        "the bytes taken back"
    );
    assert_eq!(w.limit(id), 3 * PAGE);
    // (the range must reach the limit: a limit has no hole; and it has a length)
    assert_eq!(w.revoke(vh, 0, PAGE), Err(Status::InvalidArgs));
    assert_eq!(w.revoke(vh, PAGE, 0), Err(Status::InvalidArgs));
    assert_eq!(w.limit(id), 3 * PAGE);
    // (never below the content size, rounded up to a page)
    assert_eq!(w.revoke(vh, 0, 3 * PAGE), Ok(2 * PAGE));
    assert_eq!(w.limit(id), PAGE);
    // (and never up)
    assert_eq!(w.revoke(vh, 9 * PAGE, PAGE), Ok(0));
    assert_eq!(w.limit(id), PAGE);
    // (a grant above what is left would cover a gap: refused, nothing changed)
    assert_eq!(w.grant(vh, 2 * PAGE, PAGE), Err(Status::BadState));
    assert_eq!(w.limit(id), PAGE);
    assert_eq!(w.grant(vh, PAGE, PAGE), Ok(PAGE));
    // (a revoke never waits for a writer, and does not end one: its limit is for the next section to see)
    let mut at = client();
    assert_eq!(
        w.write(id, Some(2 * PAGE), 10, 0, &mut at),
        Err(VmoError::NeedGrant)
    );
    w.wait_for_grant(10, id, at.grant_need()).unwrap();
    assert_eq!(w.revoke(vh, PAGE, PAGE), Ok(PAGE));
    assert_eq!(w.result_of(10), None, "a revoke ends no wait");
}

#[test]
fn the_calls_check_their_arguments() {
    let mut w = world();
    let (id, vh) = w.file(16, 100);
    // (no pager named yet: grant, revoke and fail of kind GRANT have nothing to act on)
    assert_eq!(w.grant(vh, 0, PAGE), Err(Status::InvalidArgs));
    assert_eq!(w.revoke(vh, 0, PAGE), Err(Status::InvalidArgs));
    assert_eq!(
        w.fail(vh, 0, PAGE, Status::Quota, GRANT),
        Err(Status::InvalidArgs)
    );
    // (a pager's VMO is not a file with a content size: BAD_STATE; a bad handle first)
    let a = [w.pager, 9999, 7, 0, 0, 0];
    assert_eq!(
        w.call(|c, m| pager_attach_grants_in(c, m, a)),
        Err(Status::BadHandle)
    );
    let a = [9999, vh, 7, 0, 0, 0];
    assert_eq!(
        w.call(|c, m| pager_attach_grants_in(c, m, a)),
        Err(Status::BadHandle)
    );
    // (a handle without RESIZE)
    let weak = w.vmo_handle(id, Rights::READ);
    let a = [w.pager, weak, 7, 0, 0, 0];
    assert_eq!(
        w.call(|c, m| pager_attach_grants_in(c, m, a)),
        Err(Status::AccessDenied)
    );
    // (STR18: a plain VMO has a content size from its creation: it takes a granter, and its record is made by the call)
    let bare = w.vmos.create(&mut w.jobs, 2).id;
    w.vmos.set_resizable(bare);
    let bh = w.vmo_handle(bare, Rights::VMO);
    assert_eq!(w.attach(bh, KEY), Ok(()));
    assert!(w.vmos.has_file(bare));
    w.attach(vh, KEY).unwrap();
    assert_eq!(
        w.attach(vh, KEY),
        Err(Status::BadState),
        "a pager is named already"
    );
    // (whole pages, not empty)
    assert_eq!(w.grant(vh, 1, PAGE), Err(Status::InvalidArgs));
    assert_eq!(w.grant(vh, 0, 100), Err(Status::InvalidArgs));
    assert_eq!(w.grant(vh, 0, 0), Err(Status::InvalidArgs));
    assert_eq!(w.revoke(vh, 5, PAGE), Err(Status::InvalidArgs));
    assert_eq!(
        w.grant(vh, 0, abi::user::TOP),
        Ok(abi::user::TOP - PAGE),
        "a grant up to the user limit: the bytes granted, from the limit the file had"
    );
    assert_eq!(
        w.grant(vh, 0, abi::user::TOP + PAGE),
        Err(Status::InvalidArgs)
    );
    // (another pager's file: ACCESS_DENIED)
    let (p2, _c2) = pager_create(&mut w.us, &mut Jobs::new(), 1, [0; 6]).unwrap();
    let a = [p2, vh, 0, PAGE, 0, 0];
    assert_eq!(
        w.call(|c, m| pager_grant_in(c, m, a)).map(|_| ()),
        Err(Status::AccessDenied)
    );
    let a = [p2, vh, 0, PAGE, 0, 0];
    assert_eq!(
        w.call(|c, m| pager_revoke_in(c, m, a)),
        Err(Status::AccessDenied)
    );
}

#[test]
fn the_servers_own_growth_ends_the_waits_its_new_limit_covers() {
    let mut w = world();
    let (id, _vh) = granted_file(&mut w, 16, 0);
    let mut at = client();
    assert_eq!(w.write(id, None, 100, 0, &mut at), Err(VmoError::NeedGrant));
    assert_eq!(w.wait_for_grant(10, id, at.grant_need()), Ok(true));
    // (the server sets the content size itself, which raises the limit: its waiters must go on, as after `pager_grant`)
    let mut at2 = client();
    while !w
        .vmos
        .set_content_size_step(&mut w.mm, &mut w.jobs, id, 2 * PAGE, 1, &mut at2)
        .unwrap()
    {}
    let vr = w.vmos_ref(id);
    let e = {
        let mut mem = kcore::vmofam::Single::new(&mut w.mm, &mut w.vmos, &mut w.jobs);
        grant_ending_of(&mut mem, vr).unwrap()
    };
    end_waits(&mut w.env, &e);
    assert_eq!(w.result_of(10), Some(Ok(())));
}

/// STR18 (review round 2): a stream records, when it is made, whether the file had a granter (`StreamObj::granted`, which the kernel's write reads as `st.commit || st.granted`): a stream made before
/// `pager_attach_grants` has `granted` false for good, one made after has it true. The rest (that a write commits inside the grant, and not before) is the suite's
/// `a_stream_made_after_a_granter_commits_inside_the_grant`.
#[test]
fn a_stream_records_whether_the_file_had_a_granter_when_it_was_made() {
    let mut w = world();
    let (id, vh) = w.file(16, 100);
    // (STR20: `granted` is the File side's alone: a stream made from the VMO handle is the server's own and has no granter to commit for it)
    let file = {
        let ksys::UserState { shared, sec, .. } = &mut w.us;
        let p = shared.procs.get(&1).unwrap();
        let mut mem = kcore::vmofam::Single::new(&mut w.mm, &mut w.vmos, &mut w.jobs);
        ksys::stream::create_file_in(
            &mut kcore::ipc::Kobjs::new(&shared.reg, sec),
            (&p.handles, JobId::ROOT),
            &mut mem,
            &[vh, u64::from(Rights::SAME.0), 0, 0, 0, 0],
        )
        .expect("a File")
    };
    let make = |w: &mut W, from: u64| -> ipc::StreamObj {
        let r = {
            let ksys::UserState { shared, sec, .. } = &mut w.us;
            let p = shared.procs.get(&1).unwrap();
            let mut mem = kcore::vmofam::Single::new(&mut w.mm, &mut w.vmos, &mut w.jobs);
            ksys::stream::create_in(
                &mut kcore::ipc::Kobjs::new(&shared.reg, sec),
                (&p.handles, JobId::ROOT),
                &mut mem,
                &[from, abi::stream::WRITE, 0, 0, 0, 0],
            )
        };
        let h = r.expect("a stream");
        let ksys::UserState { shared, sec, .. } = &mut w.us;
        let p = shared.procs.get(&1).unwrap();
        ksys::stream::stream_named(&kcore::ipc::Kobjs::new(&shared.reg, sec), &p.handles, h)
            .expect("the stream")
    };
    assert!(!w.vmos.file_has_granter(id));
    let before = make(&mut w, file.0);
    assert!(!before.granted, "no granter yet");
    w.attach(vh, KEY).unwrap();
    assert!(w.vmos.file_has_granter(id));
    let after = make(&mut w, file.0);
    assert!(
        after.granted && after.file,
        "a granter at the making, from a File"
    );
    assert!(!before.granted, "a stream made before keeps what it saw");
    let own = make(&mut w, vh);
    assert!(
        !own.granted && !own.file,
        "a stream made from the VMO handle is the server's own: no granter, whatever the file has"
    );
}

/// T394 (`abi::pager::UNUSED`): the server of an ordinary file VMO (one that is no pager's own VMO) keeps no fresh grants, so a grant that went unused is told to it by nothing: the notice is for pager's VMOs
/// (`pager_calls.rs`, `the_unused_notice_follows_a_grant_...`).
#[test]
fn an_ordinary_file_vmos_server_is_told_nothing_of_an_unused_grant() {
    let mut w = world();
    let (id, vh) = granted_file(&mut w, 16, 0);
    let mut at = client();
    assert_eq!(
        w.write(id, None, PAGE as usize, 0, &mut at),
        Err(VmoError::NeedGrant)
    );
    w.wait_for_grant(10, id, at.grant_need()).unwrap();
    assert_eq!(w.requests(), vec![[KEY, 0, PAGE, GRANT, 0]]);
    assert_eq!(w.grant(vh, 0, PAGE), Ok(PAGE));
    let vmo = w.vmos.vr(id);
    let sent = {
        let mut mem = kcore::vmofam::Single::new(&mut w.mm, &mut w.vmos, &mut w.jobs);
        grant_unused(&mut w.env, &mut mem, vmo, (0, PAGE), false)
    };
    assert!(!sent);
    assert!(w.requests().is_empty(), "no notice");
    assert_eq!(pager_leftovers(&mut w.env).0, 0, "no waiter was queued");
}
