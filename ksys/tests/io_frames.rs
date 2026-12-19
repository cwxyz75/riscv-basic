//! T297 (from T294's review): `ksys::iodomain::io_frames()` is the frame ledger's term for the frames the IOMMU's structures hold (L1: every frame is
//! a free one, a VMO's, a page table's, the IOMMU's, ...). It is a process-wide count, so this is a file of its own (one test binary, one test): it
//! must be exactly the frames `DbFrames` took from the frame database and not yet given back, on every path that takes or gives a frame (a table frame,
//! a root of several contiguous ones, a free that the database refuses).
use iommucore::TableFrames;
use kcore::frame::FrameDb;
use kcore::iodomain::{IoFrames, MSI_FRAMES, ROOT_FRAMES};
use ksys::iodomain::{io_frames, DbFrames};

mod common;
use common::iohost::IoMem;

#[test]
fn the_frames_the_iommu_holds_are_counted_exactly_as_they_are_taken_and_given_back() {
    let mem = IoMem::default();
    let mut db = FrameDb::new(5000, 64);
    let total = db.free_count();
    assert_eq!(io_frames(), 0, "nothing is held at the start");
    let mut tables = Vec::new();
    let (root, msi);
    {
        let mut f = DbFrames {
            db: &mut db,
            mem: &mem,
        };
        // table frames, one each
        for n in 1..=3u64 {
            tables.push(f.alloc().expect("a table frame"));
            assert_eq!(io_frames(), n);
        }
        // a root: several contiguous frames at once
        root = f.alloc_root().expect("a root");
        assert_eq!(io_frames(), 3 + ROOT_FRAMES);
        // an MSI page table: eight contiguous frames, aligned to their 32 KiB (IOL5)
        msi = f.alloc_msi().expect("an MSI table");
        assert_eq!(msi % (MSI_FRAMES * 4096), 0, "aligned to its size");
        assert_eq!(io_frames(), 3 + ROOT_FRAMES + MSI_FRAMES);
    }
    assert_eq!(
        total - db.free_count(),
        (3 + ROOT_FRAMES + MSI_FRAMES) as usize,
        "the count is the frames taken from the database"
    );
    {
        let mut f = DbFrames {
            db: &mut db,
            mem: &mem,
        };
        // a frame the store does not hold is refused by the database, and the count does not move (a free is counted when the database took it)
        let held = io_frames();
        let before = f.db.free_count();
        if cfg!(not(debug_assertions)) {
            f.free(60 * 4096);
            assert_eq!(io_frames(), held, "a free that was refused is not counted");
            assert_eq!(f.db.free_count(), before);
        }
        for pa in tables.drain(..) {
            f.free(pa);
        }
        assert_eq!(io_frames(), ROOT_FRAMES + MSI_FRAMES);
        f.free_msi(msi);
        assert_eq!(io_frames(), ROOT_FRAMES);
        f.free_root(root);
        assert_eq!(io_frames(), 0, "everything given back");
    }
    assert_eq!(
        db.free_count(),
        total,
        "and the frames are back in the database"
    );
    // the count is exact again after a refused allocation (no frame left): nothing is counted for it
    let mut full = FrameDb::new(9000, 2);
    let mut f = DbFrames {
        db: &mut full,
        mem: &mem,
    };
    assert!(f.alloc_root().is_none(), "no contiguous room for a root");
    assert!(
        f.alloc_msi().is_none(),
        "no contiguous room for an MSI table"
    );
    assert_eq!(io_frames(), 0, "a refused root is not counted");
    let a = f.alloc().unwrap();
    let b = f.alloc().unwrap();
    assert!(f.alloc().is_none());
    assert_eq!(io_frames(), 2, "a refused frame is not counted");
    f.free(a);
    f.free(b);
    assert_eq!(io_frames(), 0);
}
