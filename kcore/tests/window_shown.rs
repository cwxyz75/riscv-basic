//! DL4: a read-only child that holds nothing of its own shows its parent's pages. `Vmos::window_lookup` answers for its whole window at once, and the
//! oracle is the answer page by page (`Vmos::neighbour_frame`). `Vmos::frozen` follows the parent's seals.
mod common;
use common::FakeMem;
use kcore::aspace::{ChildMode, FileAt, VmoRef, Vmos};
use kcore::frame::FrameDb;
use kcore::job::{JobId, Jobs, Limits};
use kcore::Mm;

const PAGE: u64 = 4096;
const PAGES: u64 = 96;

struct World {
    mm: Mm<FakeMem>,
    jobs: Jobs,
    job: JobId,
    vmos: Vmos,
}

impl World {
    /// A root of `PAGES` pages, two of three of them written.
    fn new() -> (World, VmoRef) {
        let mut mm = Mm {
            db: FrameDb::new(4000, 2000),
            mem: FakeMem::default(),
        };
        let mut jobs = Jobs::new();
        let job = jobs.create(JobId::ROOT, Limits::UNLIMITED).unwrap();
        let mut vmos = Vmos::new();
        vmos.reserve_one().unwrap();
        let root = vmos
            .create_in(&mut jobs, PAGES, job, vmos.host_uids(1))
            .unwrap();
        for p in (0..PAGES).filter(|p| p % 3 != 1) {
            vmos.write(&mut mm, &mut jobs, root.id, p * PAGE, &[p as u8 + 1])
                .unwrap();
        }
        (
            World {
                mm,
                jobs,
                job,
                vmos,
            },
            root,
        )
    }

    fn child(&mut self, of: VmoRef, offset: u64, pages: u64, writable: bool) -> VmoRef {
        self.vmos.reserve_n(2).unwrap();
        let c = self
            .vmos
            .child_prepare_as(
                &mut self.jobs,
                of.id,
                offset,
                pages,
                self.job,
                ChildMode::Private,
                writable,
                self.vmos.host_uids(2),
            )
            .unwrap();
        self.vmos.child_attach(
            &mut self.jobs,
            c.id,
            of.id,
            offset,
            pages,
            ChildMode::Private,
        );
        c
    }

    /// Cut the content of the filed VMO `v` to `pages` pages (in bounded steps).
    fn cut(&mut self, v: VmoRef, pages: u64) {
        let mut at = FileAt::NEW;
        for _ in 0..1000 {
            let done = self
                .vmos
                .set_content_size_step(&mut self.mm, &mut self.jobs, v.id, pages * PAGE, 2, &mut at)
                .unwrap();
            if done {
                return;
            }
        }
        panic!("the cut did not end");
    }

    /// The window's answer for `v` at `first` is the page-by-page one; how many pages it had.
    fn same_as_page_by_page(&self, v: VmoRef, first: u64) -> u32 {
        let mut out = [kcore::frame::Pfn::default(); 16];
        let (mask, writable) = self
            .vmos
            .window_lookup(v.id, first, &mut out)
            .expect("answered at once");
        for (i, pfn) in out.iter().enumerate() {
            let one = self.vmos.neighbour_frame(v.id, first + i as u64);
            let at_once = (mask >> i & 1 != 0).then(|| (*pfn, writable >> i & 1 != 0));
            assert_eq!(at_once, one, "page {} of the window at {first}", i);
        }
        mask.count_ones()
    }
}

#[test]
fn a_read_only_childs_window_is_the_page_by_page_answer() {
    let (mut w, root) = World::new();
    for (offset, pages) in [(0, PAGES), (5, 40), (33, 7), (80, 16)] {
        let c = w.child(root, offset, pages, false);
        let mut seen = 0;
        // (windows inside, across the end of what the child inherits, and past it)
        for first in [0, 1, 16, 30, 64, 90, 200] {
            seen += w.same_as_page_by_page(c, first);
        }
        assert!(seen > 0, "the child at {offset} showed nothing");
    }
}

#[test]
fn a_child_with_pages_or_a_chain_is_asked_page_by_page() {
    let (mut w, root) = World::new();
    let mut out = [kcore::frame::Pfn::default(); 16];
    // (a writable child may hold pages: not answered at once, written or not)
    let writable = w.child(root, 0, PAGES, true);
    assert_eq!(w.vmos.window_lookup(writable.id, 0, &mut out), None);
    // (a grandchild: its parent has a parent)
    let read_only = w.child(root, 0, PAGES, false);
    let below = w.child(read_only, 0, PAGES, false);
    assert_eq!(w.vmos.window_lookup(below.id, 0, &mut out), None);
    assert!(w.vmos.window_lookup(read_only.id, 0, &mut out).is_some());
}

#[test]
fn a_childs_bytes_are_frozen_when_its_parents_are() {
    let (mut w, root) = World::new();
    let read_only = w.child(root, 0, PAGES, false);
    let writable = w.child(root, 0, PAGES, true);
    assert!(
        !w.vmos.frozen(read_only.id),
        "the parent can still be written"
    );
    w.vmos
        .seal(root.id, abi::vmo_seals::WRITE | abi::vmo_seals::SHRINK)
        .unwrap();
    assert!(w.vmos.frozen(root.id));
    assert!(w.vmos.frozen(read_only.id));
    assert!(!w.vmos.frozen(writable.id));
}

/// (STR3: a fault-around maps no frame past the end of a file, whether the File is the parent's or the child's, a private copy or not)
#[test]
fn a_filed_childs_window_ends_where_the_page_by_page_answer_ends() {
    for copy in [false, true] {
        // (a File of the parent, its content cut: the parent keeps its frames past the end)
        let (mut w, root) = World::new();
        let c = w.child(root, 0, PAGES, false);
        w.vmos.file_mark(root.id);
        w.cut(root, 40);
        if copy {
            w.vmos.file_copy_mark(c.id);
        }
        for first in [32, 48] {
            w.same_as_page_by_page(c, first);
        }
        // (a File of the child itself, shorter than what it inherits)
        let (mut w, root) = World::new();
        let c = w.child(root, 0, PAGES, false);
        w.vmos.child_born(c.id, 3 * PAGE, 1);
        w.vmos.file_mark(c.id);
        if copy {
            w.vmos.file_copy_mark(c.id);
        }
        w.same_as_page_by_page(c, 0);
    }
}
