//! VID5 (OD418 (4), COW1, COW2, COW3): a SNAPSHOT of a source that has at most `SHALLOW_COPY_PAGES` pages of its own inside the window gives the child copies of them and hangs it
//! under the source's hidden parent: **no hidden node is made**. The steps of the call are the kernel's: the prepare, the staging of the frames (`child_stage`), the last look
//! (`child_settle`) and the attach in one hold, the fence, the protect walk, and the fence's end (`snapshot_unfence`), which makes the copies. What is checked here:
//!
//! * the plan: 16 own pages copy and 17 take the hidden node; a window with nothing of the source's own in it needs no frame; a page out on swap or in transit, a read-only
//!   child, a window outside what the source inherits take the hidden node (a source with a pager's chain above it does not: STR23, `kcore/tests/pager_snapshot_model.rs`); a refusal of the frames takes it too and leaks nothing;
//! * the copies: each is the source's page at the end of the protect walk, the source keeps its own frames, the child's pages are its own, a hole in the window is a hole in
//!   the child, and neither sees the other's later writes (COW1);
//! * the fence: while it is up the child's pages cannot be read or written and the source cannot be written (`Busy` through the kernel's calls, `Fenced` through a
//!   fault), the source's own pages are mapped read-only, and after it a write to the source upgrades its mapping in place with no copy;
//! * the charge: the child pays its size and nothing for a hidden node (COW2), and what the prepare paid for one is credited back;
//! * a holder that lets go during the fence: the source's last handle (the walk's reference keeps its frames to copy from), the child (its staged frames go back).
mod common;
use common::FakeMem;
use kcore::aspace::{
    Access, AddressSpace, ChildMode, FaultError, VmoError, VmoRef, Vmos, SHALLOW_COPY_PAGES,
};
use kcore::frame::FrameDb;
use kcore::job::{JobId, Jobs, Limits, Resource};
use kcore::pagetable::{PageTable, Perms};
use kcore::Mm;

const PAGE: u64 = 4096;
const BASE: u64 = 0x10_0000_0000;
const FRAMES: u64 = 4000;

struct W {
    mm: Mm<FakeMem>,
    vmos: Vmos,
    jobs: Jobs,
    job: JobId,
    /// The frames the machine starts with.
    total: usize,
}

/// A SNAPSHOT part way through: attached, fenced, its protect walk not yet made.
struct Snap {
    src: VmoRef,
    child: VmoRef,
}

impl W {
    fn new() -> W {
        let mm = Mm {
            db: FrameDb::new(FRAMES, 60_000),
            mem: FakeMem::default(),
        };
        let jobs = Jobs::new();
        let job = jobs.create(JobId::ROOT, Limits::UNLIMITED).unwrap();
        let total = mm.db.free_count();
        W {
            mm,
            vmos: Vmos::new(),
            jobs,
            job,
            total,
        }
    }

    fn root(&mut self, pages: u64) -> VmoRef {
        self.vmos.reserve_one().unwrap();
        self.vmos
            .create_in(&mut self.jobs, pages, self.job, self.vmos.host_uids(1))
            .unwrap()
    }

    fn pages_charged(&self) -> u64 {
        self.jobs.usage(self.job).unwrap().get(Resource::Pages)
    }

    fn kernel_bytes(&self) -> u64 {
        self.jobs
            .usage(self.job)
            .unwrap()
            .get(Resource::KernelBytes)
    }

    fn put(&mut self, v: VmoRef, page: u64, byte: u8) {
        self.vmos
            .write(&mut self.mm, &mut self.jobs, v.id, page * PAGE, &[byte])
            .unwrap();
    }

    fn get(&mut self, v: VmoRef, page: u64) -> u8 {
        let mut b = [0u8; 1];
        self.vmos
            .read(&mut self.mm, v.id, page * PAGE, &mut b)
            .unwrap();
        b[0]
    }

    /// The whole call but the walk: prepare, stage, settle and attach, then the fence goes up (what `child_publish` does in the hold that attaches).
    fn begin(&mut self, src: VmoRef, off: u64, pages: u64) -> Snap {
        self.begin_as(src, off, pages, true, true)
    }

    fn begin_as(&mut self, src: VmoRef, off: u64, pages: u64, writable: bool, stage: bool) -> Snap {
        self.vmos.reserve_n(2).unwrap();
        let child = self
            .vmos
            .child_prepare_as(
                &mut self.jobs,
                src.id,
                off,
                pages,
                self.job,
                ChildMode::Snapshot,
                writable,
                self.vmos.host_uids(2),
            )
            .unwrap();
        if stage {
            self.vmos.child_stage(
                &mut self.mm,
                &mut self.jobs,
                (child.id, src.id),
                (off, pages),
            );
            self.vmos.child_settle(
                &mut self.mm,
                &mut self.jobs,
                (child.id, src.id),
                (off, pages),
            );
        }
        self.vmos
            .child_attach_paid(
                &mut self.jobs,
                child.id,
                src.id,
                off,
                pages,
                ChildMode::Snapshot,
            )
            .unwrap();
        self.vmos.snapshot_fence(src.id, child.id);
        Snap { src, child }
    }

    /// The fence's end (the protect walk over `spaces` first).
    fn end(&mut self, s: &Snap, spaces: &mut [AddressSpace]) {
        for sp in spaces.iter_mut() {
            sp.write_protect_vmo(&mut self.mm, s.src);
        }
        self.vmos
            .snapshot_unfence(&mut self.mm, &mut self.jobs, s.src, s.child);
    }

    /// A whole SNAPSHOT, nothing between the steps.
    fn snapshot(&mut self, src: VmoRef, off: u64, pages: u64) -> VmoRef {
        let s = self.begin(src, off, pages);
        self.end(&s, &mut []);
        s.child
    }

    /// A source that has a hidden parent and `n` pages of its own, of `pages`: the root is snapshotted once (the hidden node), then written on pages `0 .. n`, each with
    /// `0x10 + page`. The earlier child is returned too (it keeps the hidden node alive).
    fn source(&mut self, pages: u64, n: u64) -> (VmoRef, VmoRef) {
        let root = self.root(pages);
        for p in 0..pages {
            self.put(root, p, 0x40 + p as u8);
        }
        let first = self.snapshot(root, 0, pages);
        assert!(self.vmos.is_hidden(self.vmos.parent_of(root.id).unwrap()));
        for p in 0..n {
            self.put(root, p, 0x10 + p as u8);
        }
        assert_eq!(self.vmos.committed_pages(root.id), Some(n));
        (root, first)
    }

    fn space(&mut self, v: VmoRef, pages: u64, perms: Perms) -> AddressSpace {
        let mut a = AddressSpace::new(PageTable::new(&mut self.mm).unwrap());
        a.set_owner_fresh(7);
        a.map_region(&mut self.vmos, BASE, pages, v, 0, perms)
            .unwrap();
        a
    }

    fn fault(&mut self, a: &mut AddressSpace, page: u64, access: Access) -> Result<(), FaultError> {
        a.handle_fault(
            &mut self.mm,
            &mut self.vmos,
            &mut self.jobs,
            BASE + page * PAGE,
            access,
        )
    }

    fn translation(&self, a: &AddressSpace, page: u64) -> Option<(u64, bool)> {
        a.table()
            .translate(&self.mm, BASE + page * PAGE)
            .map(|t| (t.pfn, t.perms.write))
    }

    /// What every page of `v` reads, through the kernel's read.
    fn contents(&mut self, v: VmoRef, pages: u64) -> Vec<u8> {
        (0..pages).map(|p| self.get(v, p)).collect()
    }
}

/// The plan: a source with a hidden parent and 3 pages of its own, snapshotted: the child hangs beside it, no node is made, and it sees the copies.
#[test]
fn a_source_with_few_own_pages_gives_the_child_copies_and_makes_no_hidden_node() {
    let mut w = W::new();
    let (src, _first) = w.source(8, 3);
    let hidden = w.vmos.parent_of(src.id).unwrap();
    let nodes = w.vmos.count();
    let child = w.snapshot(src, 0, 8);
    assert_eq!(w.vmos.count(), nodes + 1, "the child, and no hidden node");
    assert_eq!(
        w.vmos.parent_of(child.id),
        Some(hidden),
        "beside the source"
    );
    assert_eq!(w.vmos.parent_of(src.id), Some(hidden), "the source stays");
    assert_eq!(
        w.vmos.committed_pages(src.id),
        Some(3),
        "the source keeps its pages"
    );
    assert_eq!(
        w.vmos.committed_pages(child.id),
        Some(3),
        "the child has its copies"
    );
    for p in 0..3 {
        assert_ne!(
            w.vmos.frame(child.id, p),
            w.vmos.frame(src.id, p),
            "page {p}: a copy, not the source's frame"
        );
    }
    assert_eq!(
        w.contents(child, 8),
        vec![0x10, 0x11, 0x12, 0x43, 0x44, 0x45, 0x46, 0x47],
        "the copies, and the hidden node's pages for the rest"
    );
    // (COW1: neither sees the other's later writes)
    w.put(src, 0, 0x99);
    w.put(src, 5, 0x98);
    w.put(child, 1, 0x77);
    assert_eq!(w.get(child, 0), 0x10);
    assert_eq!(w.get(child, 5), 0x45);
    assert_eq!(w.get(src, 1), 0x11);
    assert_eq!(w.get(child, 1), 0x77);
    assert_eq!(w.get(src, 0), 0x99);
    w.vmos.audit_families(true).unwrap();
    assert_eq!(w.vmos.totals(), w.vmos.recount());
}

/// The bound: 16 own pages in the window copy, 17 take the hidden node (and no frame is staged). Own pages outside the window do not count.
#[test]
fn sixteen_own_pages_copy_and_seventeen_take_the_hidden_node() {
    assert_eq!(SHALLOW_COPY_PAGES, 16, "the ticket's bound");
    for (n, shallow) in [(16u64, true), (17, false)] {
        let mut w = W::new();
        let (src, _first) = w.source(32, n);
        let nodes = w.vmos.count();
        let before = w.mm.db.free_count();
        let s = w.begin(src, 0, 32);
        let staged = w.vmos.committed_pages(s.child.id).unwrap();
        assert_eq!(
            staged,
            if shallow { n } else { 0 },
            "{n} own pages: frames staged"
        );
        assert_eq!(
            w.vmos.count(),
            nodes + if shallow { 1 } else { 2 },
            "{n} own pages: a hidden node exactly when the plan does not apply"
        );
        assert_eq!(before - w.mm.db.free_count(), staged as usize);
        w.end(&s, &mut []);
        assert_eq!(
            w.contents(s.child, 32)[..n as usize],
            (0..n).map(|p| 0x10 + p as u8).collect::<Vec<_>>()[..],
            "{n} own pages"
        );
        w.vmos.audit_families(true).unwrap();
    }
    // (a window that holds 3 of the source's 40 own pages: 3 copies)
    let mut w = W::new();
    let (src, _first) = w.source(64, 40);
    let nodes = w.vmos.count();
    let s = w.begin(src, 37, 20);
    assert_eq!(w.vmos.committed_pages(s.child.id), Some(3));
    assert_eq!(w.vmos.count(), nodes + 1);
    w.end(&s, &mut []);
    assert_eq!(w.get(s.child, 0), 0x10 + 37);
    assert_eq!(w.get(s.child, 3), 0x40 + 40);
}

/// A window with nothing of the source's own in it needs no frame, whatever the source holds outside it: no hidden node, no copy.
#[test]
fn a_window_with_none_of_the_sources_own_pages_needs_no_frame() {
    let mut w = W::new();
    let (src, _first) = w.source(16, 4);
    let nodes = w.vmos.count();
    let before = w.mm.db.free_count();
    let child = w.snapshot(src, 8, 8);
    assert_eq!(w.vmos.count(), nodes + 1);
    assert_eq!(w.mm.db.free_count(), before, "no frame was taken");
    assert_eq!(w.vmos.committed_pages(child.id), Some(0));
    assert_eq!(w.get(child, 0), 0x48);
}

/// A hole in the window (a decommit inside what the source inherits) is an own entry that shadows the page below: the child gets a hole, and reads zeros there.
#[test]
fn a_hole_in_the_window_is_a_hole_in_the_child() {
    let mut w = W::new();
    let (src, _first) = w.source(8, 2);
    let hidden = w.vmos.parent_of(src.id).unwrap();
    w.vmos
        .decommit(&mut w.mm, &mut w.jobs, src.id, 5, 1)
        .unwrap();
    assert_eq!(w.get(src, 5), 0, "the source reads zeros through its hole");
    let nodes = w.vmos.count();
    let child = w.snapshot(src, 0, 8);
    assert_eq!(w.vmos.count(), nodes + 1);
    assert_eq!(w.vmos.parent_of(child.id), Some(hidden));
    assert_eq!(
        w.get(child, 5),
        0,
        "and so does the child, not the hidden node's byte"
    );
    assert_eq!(w.get(child, 4), 0x44);
    assert_eq!(w.get(child, 1), 0x11);
    w.vmos.audit_families(true).unwrap();
}

/// What takes the hidden node: a page out on swap or in transit in the window (a copy would need a read, or the frame would go), a source with no hidden parent, a
/// window past what the source inherits, a read-only child.
#[test]
fn what_the_plan_does_not_cover_takes_the_hidden_node() {
    // out on swap
    let mut w = W::new();
    let (src, _first) = w.source(8, 3);
    let pfn = w
        .vmos
        .swap_out_page(src.id, 1, 5, &|_| false)
        .expect("the page goes out");
    w.mm.db.dec(pfn).unwrap();
    let nodes = w.vmos.count();
    let s = w.begin(src, 0, 8);
    assert_eq!(
        w.vmos.count(),
        nodes + 2,
        "a page out on swap: the hidden node"
    );
    assert_eq!(w.vmos.committed_pages(s.child.id), Some(0));
    w.end(&s, &mut []);
    // in transit to swap
    let mut w = W::new();
    let (src, _first) = w.source(8, 3);
    let nodes = w.vmos.count();
    assert!(w.vmos.swap_begin(src.id, 2, &|_| false).is_some());
    let s = w.begin(src, 0, 8);
    assert_eq!(
        w.vmos.count(),
        nodes + 2,
        "a page in transit: the hidden node"
    );
    w.end(&s, &mut []);
    // a root has no hidden parent
    let mut w = W::new();
    let root = w.root(8);
    w.put(root, 0, 1);
    let nodes = w.vmos.count();
    w.snapshot(root, 0, 8);
    assert_eq!(
        w.vmos.count(),
        nodes + 2,
        "a source with no parent: the hidden node"
    );
    // a window past what the source inherits: the source grew
    let mut w = W::new();
    let root = w.root(4);
    w.vmos.set_resizable(root.id);
    w.put(root, 0, 1);
    let first = w.snapshot(root, 0, 4);
    w.vmos.set_size(&mut w.mm, &mut w.jobs, root.id, 8).unwrap();
    w.put(root, 1, 2);
    let nodes = w.vmos.count();
    let s = w.begin(root, 0, 8);
    assert_eq!(
        w.vmos.count(),
        nodes + 2,
        "past what it inherits: the hidden node"
    );
    w.end(&s, &mut []);
    let _ = first;
    // a read-only child is charged nothing for its size and has no frame to copy into
    let mut w = W::new();
    let (src, _first) = w.source(8, 3);
    let nodes = w.vmos.count();
    let s = w.begin_as(src, 0, 8, false, true);
    assert_eq!(
        w.vmos.count(),
        nodes + 2,
        "a read-only child: the hidden node"
    );
    assert_eq!(w.vmos.committed_pages(s.child.id), Some(0));
    w.end(&s, &mut []);
    w.vmos.audit_families(true).unwrap();
}

/// The frames refused: the staging gives back what it took, the hidden node is made, and nothing leaks (the frame database's counts, the charges).
#[test]
fn frames_refused_take_the_hidden_node_and_leak_nothing() {
    let mut w = W::new();
    let (src, first) = w.source(8, 3);
    w.vmos.reserve_n(2).unwrap();
    let child = w
        .vmos
        .child_prepare(
            &mut w.jobs,
            src.id,
            0,
            8,
            w.job,
            ChildMode::Snapshot,
            w.vmos.host_uids(2),
        )
        .unwrap();
    // (every frame but two held: the third staging fails)
    let mut held = Vec::new();
    while w.mm.db.free_count() > 2 {
        held.push(w.mm.db.alloc().unwrap());
    }
    let (free, pages, bytes) = (w.mm.db.free_count(), w.pages_charged(), w.kernel_bytes());
    w.vmos
        .child_stage(&mut w.mm, &mut w.jobs, (child.id, src.id), (0, 8));
    assert_eq!(w.mm.db.free_count(), free, "the frames taken went back");
    assert_eq!((w.pages_charged(), w.kernel_bytes()), (pages, bytes));
    assert_eq!(w.vmos.committed_pages(child.id), Some(0), "nothing staged");
    w.vmos
        .child_settle(&mut w.mm, &mut w.jobs, (child.id, src.id), (0, 8));
    let nodes = w.vmos.count();
    w.vmos
        .child_attach_paid(&mut w.jobs, child.id, src.id, 0, 8, ChildMode::Snapshot)
        .unwrap();
    assert_eq!(w.vmos.count(), nodes + 1, "the hidden node");
    w.vmos.snapshot_fence(src.id, child.id);
    let (sr, cr) = (src, child);
    w.vmos.snapshot_unfence(&mut w.mm, &mut w.jobs, sr, cr);
    assert_eq!(w.mm.db.free_count(), free, "the hidden path took no frame");
    for p in held {
        w.mm.db.dec(p).unwrap();
    }
    assert_eq!(w.get(child, 0), 0x10);
    w.vmos.release(&mut w.mm, &mut w.jobs, child.id).unwrap();
    w.vmos.release(&mut w.mm, &mut w.jobs, first.id).unwrap();
    w.vmos.release(&mut w.mm, &mut w.jobs, src.id).unwrap();
    assert_eq!(w.vmos.count(), 0);
    assert_eq!(w.mm.db.free_count(), w.total, "no frame left");
}

/// COW2 and the charge: the child pays its size, and nothing for a hidden node; what the prepare paid for one is credited back at the attach. Compared with the hidden path
/// of the same source (no staging, the plan that takes the hidden node).
#[test]
fn the_child_is_charged_its_size_and_nothing_for_a_hidden_node() {
    let mut w = W::new();
    let (src, _first) = w.source(8, 3);
    let (pages, bytes) = (w.pages_charged(), w.kernel_bytes());
    let s = w.begin(src, 0, 8);
    w.end(&s, &mut []);
    assert_eq!(w.pages_charged(), pages + 8, "the child's size, whole");
    assert_eq!(
        w.kernel_bytes(),
        bytes + 8u64.div_ceil(64) * kcore::pagemap::LEAF_BYTES,
        "the child's index floor, and no node's"
    );
    assert!(
        w.vmos.frames_held() <= w.vmos.charged_pages(),
        "no VMO holds more frames than it is charged for"
    );
    assert_eq!(w.pages_charged(), w.vmos.charged_pages());
    assert_eq!(w.vmos.totals(), w.vmos.recount());
    let promised_shallow = w.vmos.totals().promised;
    // the same SNAPSHOT by the hidden path (no frames staged: the plan's own pages are not what the child was prepared for) is charged for the node's frames too
    let mut h = W::new();
    let (src, _first) = h.source(8, 3);
    let (pages, _) = (h.pages_charged(), h.kernel_bytes());
    let s = h.begin_as(src, 0, 8, true, false);
    h.end(&s, &mut []);
    assert!(
        h.pages_charged() > pages + 8,
        "the hidden node's frames are charged on the hidden path"
    );
    // (the index the node would have been promised stays unpromised: the prepare's promise for it goes with the credit)
    assert!(
        promised_shallow < h.vmos.totals().promised,
        "a shallow SNAPSHOT promises no hidden node's index: {promised_shallow} against {}",
        h.vmos.totals().promised
    );
}

/// The fence: while it is up the child's staged pages cannot be read or written, the source cannot be written (a page of its own included) and its pages are not mapped
/// writable; a read of the source is not held; after the fence's end everything is as ordinary memory.
#[test]
fn while_the_fence_is_up_the_staged_pages_and_the_sources_writes_are_held_off() {
    let mut w = W::new();
    let (src, _first) = w.source(8, 3);
    let s = w.begin(src, 0, 8);
    // the kernel's calls: a read of a staged page of the child, a write to the child, a write to the source (a page of its own and another)
    let mut b = [0u8; 1];
    assert_eq!(
        w.vmos.read(&mut w.mm, s.child.id, 0, &mut b),
        Err(VmoError::Busy),
        "a read of a staged page is held off"
    );
    w.vmos.take_need().expect("the wait is posted");
    assert_eq!(
        w.vmos
            .read(&mut w.mm, s.child.id, 5 * PAGE, &mut b)
            .map(|()| b[0]),
        Ok(0x45),
        "a page the child does not hold reads through the hidden node"
    );
    assert_eq!(
        w.vmos.write(&mut w.mm, &mut w.jobs, s.child.id, 0, &[1]),
        Err(VmoError::Busy)
    );
    assert_eq!(
        w.vmos.write(&mut w.mm, &mut w.jobs, s.src.id, PAGE, &[1]),
        Err(VmoError::Busy),
        "a write to the source's own page"
    );
    assert_eq!(
        w.vmos
            .write(&mut w.mm, &mut w.jobs, s.src.id, 6 * PAGE, &[1]),
        Err(VmoError::Busy),
        "a write to a page it inherits"
    );
    assert_eq!(w.get(s.src, 1), 0x11, "a read of the source is not held");
    // faults through mappings: the child's staged page, the source's writes; a read of the source maps its own page read-only
    let mut cs = w.space(s.child, 8, Perms::RW);
    let mut ss = w.space(s.src, 8, Perms::RW);
    assert_eq!(w.fault(&mut cs, 0, Access::Read), Err(FaultError::Fenced));
    assert_eq!(w.fault(&mut cs, 0, Access::Write), Err(FaultError::Fenced));
    assert_eq!(w.fault(&mut ss, 1, Access::Write), Err(FaultError::Fenced));
    w.fault(&mut ss, 1, Access::Read).unwrap();
    let (frame, writable) = w.translation(&ss, 1).unwrap();
    assert_eq!(Some(frame), w.vmos.frame(s.src.id, 1));
    assert!(
        !writable,
        "the source's own page is mapped read-only while the copies are owed"
    );
    // (what a fault-around or a process_map may map of the source's own pages meanwhile is read-only too)
    assert_eq!(
        w.vmos.frame_info(s.src.id, 2),
        Some((w.vmos.frame(s.src.id, 2).unwrap(), false)),
        "frame_info of a source's own page during the fence: not writable"
    );
    w.fault(&mut ss, 0, Access::Read).unwrap();
    let mapped: Vec<_> = (0..3).filter_map(|p| w.translation(&ss, p)).collect();
    assert!(
        mapped.len() >= 2,
        "the fault-around mapped a neighbour of the source's page"
    );
    assert!(
        mapped.iter().all(|t| !t.1),
        "no translation of a source's own page is writable during the fence"
    );
    // the fault-around maps no staged page of the child either
    w.fault(&mut cs, 6, Access::Read).unwrap();
    for p in 0..3 {
        assert_eq!(
            w.translation(&cs, p),
            None,
            "page {p}: a staged page is not mapped by a fault-around"
        );
    }
    w.vmos
        .audit_families(true)
        .expect("a pending copy is inside its fence");
    w.end(&s, &mut []);
    assert!(!w.vmos.is_snapshotting(s.src.id) && !w.vmos.is_snapshotting(s.child.id));
    assert_eq!(w.get(s.child, 0), 0x10);
    w.fault(&mut cs, 0, Access::Read).unwrap();
    assert_eq!(
        w.translation(&cs, 0).map(|t| t.0),
        w.vmos.frame(s.child.id, 0)
    );
    w.vmos.audit_families(true).unwrap();
    cs.destroy(&mut w.mm, &mut w.vmos, &mut w.jobs);
    ss.destroy(&mut w.mm, &mut w.vmos, &mut w.jobs);
}

/// After the fence a write fault on one of the source's own pages (which the protect walk made read-only) **upgrades the mapping in place**: the same frame, no copy, no
/// frame taken, and the child's copy is untouched.
#[test]
fn a_write_to_the_sources_own_page_after_the_fence_upgrades_the_mapping_in_place() {
    let mut w = W::new();
    let (src, _first) = w.source(8, 3);
    let mut ss = w.space(src, 8, Perms::RW);
    // (the source's space holds a writable translation of its own page before the SNAPSHOT: the protect walk takes the permission away)
    w.fault(&mut ss, 1, Access::Write).unwrap();
    let (frame, writable) = w.translation(&ss, 1).unwrap();
    assert!(writable);
    let s = w.begin(src, 0, 8);
    w.end(&s, std::slice::from_mut(&mut ss));
    assert_eq!(
        w.translation(&ss, 1),
        Some((frame, false)),
        "read-only after the walk"
    );
    let free = w.mm.db.free_count();
    w.fault(&mut ss, 1, Access::Write).unwrap();
    assert_eq!(
        w.translation(&ss, 1),
        Some((frame, true)),
        "the same frame, writable"
    );
    assert_eq!(w.mm.db.free_count(), free, "no frame was taken: no copy");
    assert_eq!(
        w.vmos.frame(src.id, 1),
        Some(frame),
        "the source still owns it"
    );
    kcore::pagetable::PhysMem::write_u64(&mut w.mm.mem, frame << 12, 0xfeed);
    assert_eq!(w.get(s.child, 1), 0x11, "the child's copy did not change");
    // (a page the source only inherits is copied, as before)
    w.fault(&mut ss, 6, Access::Write).unwrap();
    assert_ne!(w.vmos.frame(src.id, 6), w.vmos.frame(s.child.id, 6));
    assert_eq!(w.mm.db.free_count(), free - 1);
    ss.destroy(&mut w.mm, &mut w.vmos, &mut w.jobs);
}

/// A store that lands before the protect walk reaches a space is in the copy (the snapshot's instant is the end of the walk); one after is held off and is not.
#[test]
fn a_store_before_the_protect_walk_is_in_the_copy_and_one_after_it_is_not() {
    let mut w = W::new();
    let (src, _first) = w.source(8, 3);
    let mut ss = w.space(src, 8, Perms::RW);
    w.fault(&mut ss, 2, Access::Write).unwrap();
    let (frame, _) = w.translation(&ss, 2).unwrap();
    let s = w.begin(src, 0, 8);
    // (the space still holds its writable translation: the walk has not reached it)
    kcore::pagetable::PhysMem::write_u64(&mut w.mm.mem, frame << 12, 0xabcd);
    w.end(&s, std::slice::from_mut(&mut ss));
    let mut b = [0u8; 8];
    w.vmos
        .read(&mut w.mm, s.child.id, 2 * PAGE, &mut b)
        .unwrap();
    assert_eq!(
        u64::from_le_bytes(b),
        0xabcd,
        "the store before the walk is in the copy"
    );
    w.fault(&mut ss, 2, Access::Write).unwrap();
    kcore::pagetable::PhysMem::write_u64(&mut w.mm.mem, frame << 12, 0xdcba);
    w.vmos
        .read(&mut w.mm, s.child.id, 2 * PAGE, &mut b)
        .unwrap();
    assert_eq!(
        u64::from_le_bytes(b),
        0xabcd,
        "the store after is the source's"
    );
    ss.destroy(&mut w.mm, &mut w.vmos, &mut w.jobs);
}

/// The source's last handle closes while the fence is up: the walk's reference keeps its frames, the copies are made from them, and the source goes at the fence's end.
#[test]
fn a_source_closed_during_the_fence_is_copied_from_and_goes_at_its_end() {
    let mut w = W::new();
    let (src, first) = w.source(8, 3);
    let s = w.begin(src, 0, 8);
    w.vmos.release(&mut w.mm, &mut w.jobs, src.id).unwrap();
    assert!(w.vmos.exists(src.id), "the walk's reference keeps it");
    w.end(&s, &mut []);
    assert!(!w.vmos.exists(src.id), "and gives it up at the end");
    assert_eq!(
        w.contents(s.child, 8),
        vec![0x10, 0x11, 0x12, 0x43, 0x44, 0x45, 0x46, 0x47]
    );
    w.vmos.audit_families(true).unwrap();
    w.vmos.release(&mut w.mm, &mut w.jobs, s.child.id).unwrap();
    w.vmos.release(&mut w.mm, &mut w.jobs, first.id).unwrap();
    assert_eq!(w.vmos.count(), 0, "no VMO left, the hidden node included");
    assert_eq!(w.mm.db.free_count(), w.total, "no frame left");
    assert_eq!(w.pages_charged(), 0);
    assert_eq!(w.kernel_bytes(), 0);
}

/// The child's last handle closes while the fence is up: its staged frames go back with it, the fence's end finds nothing to fill, and the source is whole.
#[test]
fn a_child_closed_during_the_fence_gives_its_staged_frames_back() {
    let mut w = W::new();
    let (src, first) = w.source(8, 3);
    let free = w.mm.db.free_count();
    let s = w.begin(src, 0, 8);
    assert_eq!(w.mm.db.free_count(), free - 3, "three frames staged");
    w.vmos.release(&mut w.mm, &mut w.jobs, s.child.id).unwrap();
    assert_eq!(w.mm.db.free_count(), free, "the staged frames went back");
    w.end(&s, &mut []);
    assert!(!w.vmos.is_snapshotting(src.id));
    assert_eq!(w.get(src, 0), 0x10);
    w.put(src, 0, 5);
    w.vmos.audit_families(true).unwrap();
    assert_eq!(
        w.vmos.refs(src.id),
        Some(1),
        "the walk's reference is given up"
    );
    w.vmos.release(&mut w.mm, &mut w.jobs, first.id).unwrap();
    w.vmos.release(&mut w.mm, &mut w.jobs, src.id).unwrap();
    assert_eq!(w.vmos.count(), 0);
    assert_eq!(w.mm.db.free_count(), w.total);
}

/// The source changes between the prepare and the attach (the object is made with the section ended): the plan is looked at again in the attach's hold, and a window that
/// holds other pages than the ones staged takes the hidden node, the staged frames going back.
#[test]
fn a_source_that_changed_since_the_prepare_takes_the_hidden_node_and_the_staged_frames_go_back() {
    let mut w = W::new();
    let (src, _first) = w.source(8, 3);
    w.vmos.reserve_n(2).unwrap();
    let child = w
        .vmos
        .child_prepare(
            &mut w.jobs,
            src.id,
            0,
            8,
            w.job,
            ChildMode::Snapshot,
            w.vmos.host_uids(2),
        )
        .unwrap();
    let free = w.mm.db.free_count();
    w.vmos
        .child_stage(&mut w.mm, &mut w.jobs, (child.id, src.id), (0, 8));
    assert_eq!(w.mm.db.free_count(), free - 3);
    // (another thread writes a fourth page of the source)
    w.put(src, 4, 0x55);
    assert_eq!(w.mm.db.free_count(), free - 4);
    w.vmos
        .child_settle(&mut w.mm, &mut w.jobs, (child.id, src.id), (0, 8));
    assert_eq!(
        w.mm.db.free_count(),
        free - 1,
        "the staged frames went back"
    );
    let nodes = w.vmos.count();
    w.vmos
        .child_attach_paid(&mut w.jobs, child.id, src.id, 0, 8, ChildMode::Snapshot)
        .unwrap();
    assert_eq!(w.vmos.count(), nodes + 1, "the hidden node");
    w.vmos.snapshot_fence(src.id, child.id);
    w.vmos.snapshot_unfence(&mut w.mm, &mut w.jobs, src, child);
    assert_eq!(
        w.get(child, 4),
        0x55,
        "the page the source wrote is in the child's view"
    );
    assert_eq!(w.get(child, 0), 0x10);
}

/// A write between the prepare and the attach that takes a page the source did not own is not in the staged set either: the same answer. (A page the source loses
/// takes the hidden node too.)
#[test]
fn a_source_that_lost_a_page_since_the_prepare_takes_the_hidden_node() {
    let mut w = W::new();
    let (src, _first) = w.source(8, 3);
    w.vmos.reserve_n(2).unwrap();
    let child = w
        .vmos
        .child_prepare(
            &mut w.jobs,
            src.id,
            0,
            8,
            w.job,
            ChildMode::Snapshot,
            w.vmos.host_uids(2),
        )
        .unwrap();
    w.vmos
        .child_stage(&mut w.mm, &mut w.jobs, (child.id, src.id), (0, 8));
    w.vmos
        .decommit(&mut w.mm, &mut w.jobs, src.id, 2, 1)
        .unwrap();
    let free = w.mm.db.free_count();
    w.vmos
        .child_settle(&mut w.mm, &mut w.jobs, (child.id, src.id), (0, 8));
    assert_eq!(w.mm.db.free_count(), free + 3);
    assert_eq!(w.vmos.committed_pages(child.id), Some(0));
}

/// A SNAPSHOT of a PRIVATE child (its parent is the source it sees through, not a hidden node) takes the hidden node: the shallow plan hangs a child beside the source
/// under the **hidden** node it shares, and there is none.
#[test]
fn a_source_whose_parent_is_not_hidden_takes_the_hidden_node() {
    let mut w = W::new();
    let root = w.root(8);
    for p in 0..8 {
        w.put(root, p, 0x40 + p as u8);
    }
    w.vmos.reserve_n(2).unwrap();
    let kid = w
        .vmos
        .child_prepare(
            &mut w.jobs,
            root.id,
            0,
            8,
            w.job,
            ChildMode::Private,
            w.vmos.host_uids(2),
        )
        .unwrap();
    w.vmos
        .child_attach_paid(&mut w.jobs, kid.id, root.id, 0, 8, ChildMode::Private)
        .unwrap();
    w.put(kid, 1, 0x11);
    assert!(!w.vmos.is_hidden(w.vmos.parent_of(kid.id).unwrap()));
    let nodes = w.vmos.count();
    let s = w.begin(kid, 0, 8);
    assert_eq!(
        w.vmos.count(),
        nodes + 2,
        "a parent that is not hidden: the hidden node"
    );
    assert_eq!(w.vmos.committed_pages(s.child.id), Some(0));
    w.end(&s, &mut []);
    assert_eq!(w.get(s.child, 1), 0x11);
    assert_eq!(w.get(s.child, 2), 0x42);
    w.vmos.audit_families(true).unwrap();
}

/// A page the source gives up since the prepare is a hole in its index, not a gap (`decommit` makes it one even where its hidden parent has nothing to show), so the
/// window the attach finds has another entry than the staged set (a hole where a frame was) and the source's new page is a third: the hidden node, with the staged frames
/// back.
#[test]
fn a_page_the_source_gave_up_and_another_it_gained_since_the_prepare_take_the_hidden_node() {
    let mut w = W::new();
    let root = w.root(8);
    for p in 4..8 {
        w.put(root, p, 0x40 + p as u8);
    }
    let _first = w.snapshot(root, 0, 8);
    assert!(w.vmos.is_hidden(w.vmos.parent_of(root.id).unwrap()));
    w.put(root, 0, 0x10);
    w.put(root, 2, 0x12);
    w.vmos.reserve_n(2).unwrap();
    let child = w
        .vmos
        .child_prepare(
            &mut w.jobs,
            root.id,
            0,
            8,
            w.job,
            ChildMode::Snapshot,
            w.vmos.host_uids(2),
        )
        .unwrap();
    w.vmos
        .child_stage(&mut w.mm, &mut w.jobs, (child.id, root.id), (0, 8));
    assert_eq!(w.vmos.committed_pages(child.id), Some(2));
    w.vmos
        .decommit(&mut w.mm, &mut w.jobs, root.id, 0, 1)
        .unwrap();
    w.put(root, 1, 0x11);
    assert_eq!(
        w.vmos.committed_pages(root.id),
        Some(2),
        "two frames again, pages 1 and 2 (page 0 is a hole)"
    );
    let free = w.mm.db.free_count();
    w.vmos
        .child_settle(&mut w.mm, &mut w.jobs, (child.id, root.id), (0, 8));
    assert_eq!(
        w.mm.db.free_count(),
        free + 2,
        "the staged frames went back"
    );
    assert_eq!(w.vmos.committed_pages(child.id), Some(0));
}

/// Review F1: a child staged with **holes only** (the source's own entries in the window are holes) is re-validated at the attach like any other. The source's page 2 is a hole
/// when the child is staged; another thread writes it before the attach; the hidden path is taken, the stale hole is gone, and the child sees the page as the source
/// had it at the attach.
#[test]
fn a_child_staged_with_only_holes_is_checked_at_the_attach() {
    let mut w = W::new();
    let (src, _first) = w.source(8, 0);
    w.vmos
        .decommit(&mut w.mm, &mut w.jobs, src.id, 2, 1)
        .unwrap();
    w.vmos.reserve_n(2).unwrap();
    let child = w
        .vmos
        .child_prepare(
            &mut w.jobs,
            src.id,
            0,
            8,
            w.job,
            ChildMode::Snapshot,
            w.vmos.host_uids(2),
        )
        .unwrap();
    w.vmos
        .child_stage(&mut w.mm, &mut w.jobs, (child.id, src.id), (0, 8));
    assert_eq!(
        w.vmos.committed_pages(child.id),
        Some(0),
        "only a hole is staged"
    );
    // (another thread writes the page the source had as a hole)
    w.put(src, 2, 0x99);
    w.vmos
        .child_settle(&mut w.mm, &mut w.jobs, (child.id, src.id), (0, 8));
    let nodes = w.vmos.count();
    w.vmos
        .child_attach_paid(&mut w.jobs, child.id, src.id, 0, 8, ChildMode::Snapshot)
        .unwrap();
    assert_eq!(w.vmos.count(), nodes + 1, "the hidden node");
    w.vmos.snapshot_fence(src.id, child.id);
    w.vmos.snapshot_unfence(&mut w.mm, &mut w.jobs, src, child);
    assert_eq!(
        w.get(child, 2),
        0x99,
        "the child sees the page as it was at the attach, not the stale hole"
    );
    w.vmos.audit_families(true).unwrap();
}

/// Review F2: the swap sweep does not take a frame staged for a shallow SNAPSHOT's copy (the fill would meet it in transit and the write-out would commit zeros).
#[test]
fn the_swap_sweep_leaves_a_staged_frame_alone() {
    let mut w = W::new();
    let (src, _first) = w.source(8, 3);
    w.vmos.reserve_n(2).unwrap();
    let child = w
        .vmos
        .child_prepare(
            &mut w.jobs,
            src.id,
            0,
            8,
            w.job,
            ChildMode::Snapshot,
            w.vmos.host_uids(2),
        )
        .unwrap();
    w.vmos
        .child_stage(&mut w.mm, &mut w.jobs, (child.id, src.id), (0, 8));
    assert_eq!(w.vmos.committed_pages(child.id), Some(3));
    assert!(
        w.vmos.swap_begin(child.id, 0, &|_| false).is_none(),
        "a staged frame is not begun on"
    );
    w.vmos
        .child_settle(&mut w.mm, &mut w.jobs, (child.id, src.id), (0, 8));
    w.vmos
        .child_attach_paid(&mut w.jobs, child.id, src.id, 0, 8, ChildMode::Snapshot)
        .unwrap();
    w.vmos.snapshot_fence(src.id, child.id);
    w.vmos.snapshot_unfence(&mut w.mm, &mut w.jobs, src, child);
    assert_eq!(w.get(child, 1), 0x11);
}

/// Review F4: a chunked decommit of the source that began after the prepare and before the attach takes the hidden node (the staged pages might be holes by the fence's end).
#[test]
fn a_decommit_under_way_in_the_source_at_the_attach_takes_the_hidden_node() {
    let mut w = W::new();
    let (src, _first) = w.source(100, 3);
    w.vmos.reserve_n(2).unwrap();
    let child = w
        .vmos
        .child_prepare(
            &mut w.jobs,
            src.id,
            0,
            100,
            w.job,
            ChildMode::Snapshot,
            w.vmos.host_uids(2),
        )
        .unwrap();
    w.vmos
        .child_stage(&mut w.mm, &mut w.jobs, (child.id, src.id), (0, 100));
    assert_eq!(w.vmos.committed_pages(child.id), Some(3));
    assert_eq!(
        w.vmos.range_begin(&mut w.jobs, src.id, 0, 100, None),
        Ok(true)
    );
    let free = w.mm.db.free_count();
    w.vmos
        .child_settle(&mut w.mm, &mut w.jobs, (child.id, src.id), (0, 100));
    assert_eq!(
        w.mm.db.free_count(),
        free + 3,
        "the staged frames went back"
    );
    assert_eq!(w.vmos.committed_pages(child.id), Some(0));
}

/// Opus review of VID5b, finding 1: another SNAPSHOT that takes the source's pages over into a hidden node between this one's prepare and attach, and a later write to a
/// different page, leave the same count and kinds of own entries as were staged, at other pages. The staged set is compared with the source's entries page for page: the
/// hidden node, not copies of pages that are no longer there.
#[test]
fn a_take_over_and_a_write_to_another_page_since_the_prepare_take_the_hidden_node() {
    let mut w = W::new();
    let (src, _first) = w.source(64, 0);
    w.put(src, 3, 0x13);
    for p in 20..40 {
        w.put(src, p, 0x30 + p as u8);
    }
    w.vmos.reserve_n(2).unwrap();
    let child = w
        .vmos
        .child_prepare(
            &mut w.jobs,
            src.id,
            0,
            16,
            w.job,
            ChildMode::Snapshot,
            w.vmos.host_uids(2),
        )
        .unwrap();
    w.vmos
        .child_stage(&mut w.mm, &mut w.jobs, (child.id, src.id), (0, 16));
    assert_eq!(w.vmos.committed_pages(child.id), Some(1));
    // (another thread: a whole SNAPSHOT of 21 own pages takes the hidden node, which takes them over; then a write to page 7)
    w.snapshot(src, 0, 40);
    w.put(src, 7, 0x77);
    w.vmos
        .child_settle(&mut w.mm, &mut w.jobs, (child.id, src.id), (0, 16));
    w.vmos
        .child_attach_paid(&mut w.jobs, child.id, src.id, 0, 16, ChildMode::Snapshot)
        .unwrap();
    w.vmos.snapshot_fence(src.id, child.id);
    w.vmos.snapshot_unfence(&mut w.mm, &mut w.jobs, src, child);
    assert_eq!(w.get(child, 3), 0x13);
    assert_eq!(w.get(child, 7), 0x77);
    w.vmos.audit_families(true).unwrap();
}

/// Opus review of VID5b, finding 2: a SNAPSHOT (shallow, or one that makes a hidden node) whose attach finds another SNAPSHOT's fence up on the source is refused BUSY with
/// the fence's need posted, and nothing is attached; after the walk's end the attach goes through and the child sees the source as it was at its own attach.
#[test]
fn an_attach_that_finds_another_snapshots_fence_on_the_source_waits_for_it() {
    for second_shallow in [true, false] {
        let mut w = W::new();
        let (src, _first) = w.source(64, if second_shallow { 3 } else { 20 });
        let (pages, first_window) = if second_shallow { (8, 8) } else { (40, 8) };
        w.vmos.reserve_n(2).unwrap();
        let child = w
            .vmos
            .child_prepare(
                &mut w.jobs,
                src.id,
                0,
                pages,
                w.job,
                ChildMode::Snapshot,
                w.vmos.host_uids(2),
            )
            .unwrap();
        w.vmos
            .child_stage(&mut w.mm, &mut w.jobs, (child.id, src.id), (0, pages));
        // (another thread's SNAPSHOT of the first pages gets as far as its fence)
        let s = w.begin(src, 0, first_window);
        w.vmos
            .child_settle(&mut w.mm, &mut w.jobs, (child.id, src.id), (0, pages));
        let free = w.mm.db.free_count();
        let nodes = w.vmos.count();
        assert_eq!(
            w.vmos
                .child_attach_paid(&mut w.jobs, child.id, src.id, 0, pages, ChildMode::Snapshot),
            Err(VmoError::Busy),
            "shallow: {second_shallow}"
        );
        assert!(w.vmos.take_need().is_some(), "the fence's need is posted");
        assert_eq!((w.mm.db.free_count(), w.vmos.count()), (free, nodes));
        w.end(&s, &mut []);
        w.vmos
            .child_settle(&mut w.mm, &mut w.jobs, (child.id, src.id), (0, pages));
        w.vmos
            .child_attach_paid(&mut w.jobs, child.id, src.id, 0, pages, ChildMode::Snapshot)
            .unwrap();
        w.vmos.snapshot_fence(src.id, child.id);
        w.vmos.snapshot_unfence(&mut w.mm, &mut w.jobs, src, child);
        assert_eq!(w.get(child, 1), 0x11, "shallow: {second_shallow}");
        assert_eq!(w.get(s.child, 1), 0x11);
        w.vmos.audit_families(true).unwrap();
    }
}
