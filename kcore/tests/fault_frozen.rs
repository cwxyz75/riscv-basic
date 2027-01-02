//! A fault on bytes fixed for good (`Vmos::frozen`: sealed against writes and shrinking, no parent, no pager) takes the frames' references under the family's
//! lock and puts the entries in after it, under the address space's lock alone (INVARIANTS M3). Between the two, swap-out may try to take a page: the
//! references must be what stops it. The control: with no reference taken before the entry, `a_write_out_between_the_references_and_the_entries_gives_up`
//! stages the page and fails.
mod common;
use common::FakeMem;
use kcore::aspace::{Access, AddressSpace, ChildMode, VmoRef, Vmos};
use kcore::frame::FrameDb;
use kcore::job::{JobId, Jobs, JobsAt, Limits, SwapAttach};
use kcore::pagetable::{PageTable, Perms};
use kcore::swap::{self, Area, Stage};
use kcore::vmofam::{MemAccess, Sec, Single};
use kcore::Mm;

const PAGE: u64 = 4096;
const BASE: u64 = 0x4000_0000;
const PAGES: u64 = 16;
const AREA: u64 = 1;

/// A `Single` that runs `meanwhile` when the fault ends its family section, which it does only to map after the lock.
struct Meanwhile<'a, F: FnMut(&mut Single<'a, FakeMem>)> {
    inner: Single<'a, FakeMem>,
    meanwhile: F,
    ran: u32,
}

impl<'a, F: FnMut(&mut Single<'a, FakeMem>)> MemAccess<FakeMem> for Meanwhile<'a, F> {
    fn fam_keyed(&mut self, r: VmoRef, key: u64) -> Sec<'_, FakeMem> {
        self.inner.fam_keyed(r, key)
    }
    fn family_of(&mut self, r: VmoRef) -> Sec<'_, FakeMem> {
        self.inner.family_of(r)
    }
    fn uids(&mut self, n: u64) -> Result<u64, abi::status::Status> {
        self.inner.uids(n)
    }
    fn fresh(&mut self) -> Result<Sec<'_, FakeMem>, abi::status::Status> {
        self.inner.fresh()
    }
    fn jobs(&mut self) -> &Jobs {
        self.inner.jobs()
    }
    fn ledger(&mut self) -> &mut dyn JobsAt {
        self.inner.ledger()
    }
    fn end(&mut self) {
        self.inner.end();
        self.ran += 1;
        (self.meanwhile)(&mut self.inner);
    }
    fn mm(&mut self) -> &mut Mm<FakeMem> {
        self.inner.mm()
    }
    fn jobs_mm(&mut self) -> (&mut dyn JobsAt, &mut Mm<FakeMem>) {
        self.inner.jobs_mm()
    }
    fn transit(&mut self, delta: i64) {
        self.inner.transit(delta)
    }
    fn notices(&mut self) -> Option<Sec<'_, FakeMem>> {
        self.inner.notices()
    }
    fn reclaimable(&mut self) -> Option<Sec<'_, FakeMem>> {
        self.inner.reclaimable()
    }
    fn swappable(&mut self) -> Option<Sec<'_, FakeMem>> {
        self.inner.swappable()
    }
    fn hold_nodes(&mut self) -> &mut dyn kcore::hold::HoldNodes {
        self.inner.hold_nodes()
    }
}

#[test]
fn a_write_out_between_the_references_and_the_entries_gives_up() {
    write_out_in_the_gap(false);
}

/// (DL4: the same through a read-only child that only shows the sealed root; the pages are the root's, so the write-out is tried on the root)
#[test]
fn a_write_out_of_the_parents_page_gives_up_under_a_childs_fault() {
    write_out_in_the_gap(true);
}

fn write_out_in_the_gap(through_child: bool) {
    let mut mm = Mm {
        db: FrameDb::new(4000, 2000),
        mem: FakeMem::default(),
    };
    let mut jobs = Jobs::new();
    let job = jobs.create(JobId::ROOT, Limits::UNLIMITED).unwrap();
    let mut window = Vec::new();
    for _ in 0..4 {
        let f = mm.db.alloc().unwrap();
        mm.db.pin(f).unwrap();
        window.push(f);
    }
    let mut area = Area::new(AREA, VmoRef { id: 0, uid: 0 }, window).unwrap();
    assert_eq!(jobs.swap_attach(AREA, 64, None), SwapAttach::Ok);
    swap::set_on();
    let mut vmos = Vmos::new();
    vmos.reserve_one().unwrap();
    let v = vmos
        .create_in(&mut jobs, PAGES, job, vmos.host_uids(1))
        .unwrap();
    for p in 0..PAGES {
        vmos.write(&mut mm, &mut jobs, v.id, p * PAGE, &[p as u8 + 1])
            .unwrap();
    }
    vmos.seal(v.id, abi::vmo_seals::WRITE | abi::vmo_seals::SHRINK)
        .unwrap();
    assert!(vmos.frozen(v.id));
    let mapped = if through_child {
        vmos.reserve_n(2).unwrap();
        let c = vmos
            .child_prepare_as(
                &mut jobs,
                v.id,
                0,
                PAGES,
                job,
                ChildMode::Private,
                false,
                vmos.host_uids(2),
            )
            .unwrap();
        vmos.child_attach(&mut jobs, c.id, v.id, 0, PAGES, ChildMode::Private);
        assert!(vmos.frozen(c.id));
        c
    } else {
        v
    };
    let mut a = AddressSpace::new(PageTable::new(&mut mm).unwrap());
    let text = Perms {
        read: true,
        write: false,
        exec: true,
        user: true,
    };
    a.map_region(&mut vmos, BASE, PAGES, mapped, 0, text)
        .unwrap();

    let mut answers = Vec::new();
    let mut acc = Meanwhile {
        inner: Single::new(&mut mm, &mut vmos, &mut jobs),
        meanwhile: |one: &mut Single<'_, FakeMem>| {
            // (the faulting page and a neighbour: a reference on each, no entry yet)
            for page in [3, 7] {
                let pfn = swap::out_begin(one, v, page).expect("the page is the sweep's to take");
                let refs = one.mm().db.refs(pfn);
                answers.push((refs, swap::out_stage(one, &mut area, v, page, pfn)));
            }
        },
        ran: 0,
    };
    a.handle_fault_flushed_in(&mut acc, BASE + 3 * PAGE, Access::Exec, &mut |_| {})
        .unwrap();
    assert_eq!(acc.ran, 1, "the entries went in after the family's section");
    drop(acc);
    // (the index's reference, the fault's, and the write-out's pin)
    assert_eq!(
        answers,
        [(Some(3), Stage::GivenUp), (Some(3), Stage::GivenUp)]
    );
    for p in 0..PAGES {
        let pfn = a.table().translate(&mm, BASE + p * PAGE).unwrap().pfn;
        assert_eq!(vmos.frame_info(v.id, p).map(|f| f.0), Some(pfn), "page {p}");
        assert_eq!(
            mm.db.refs(pfn),
            Some(2),
            "page {p}: the index and the entry"
        );
    }
    a.unmap_region(&mut mm, &mut vmos, &mut jobs, BASE).unwrap();
    for p in 0..PAGES {
        let pfn = vmos.frame_info(v.id, p).unwrap().0;
        assert_eq!(mm.db.refs(pfn), Some(1), "page {p}: the index alone");
    }
}
