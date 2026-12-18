//! A page-table build takes its frames first, all or nothing (AVR6b): the count of free frames it checks is the machine's of the moment, and another hart
//! takes frames between that count and the walk, so an allocation that is refused after the count passed is `NoMemory` with nothing built and every frame the build
//! had taken given back, not a panic. The allocator here fails after `k` frames whatever it has free.
//!
//! Negative controls (each must fail this test): `fault-tables-count-then-expect` (no frames taken first: the walk's own take is refused and panics) and
//! `fault-tables-keep-chain` (the frames taken before a refusal are not given back).
mod common;
use common::FakeMem;
use kcore::buddy::{AuditError, Link};
use kcore::frame::{FrameDb, FrameSource, Pfn, Record};
use kcore::pagetable::{MapError, PageTable, Sv39};
use kcore::palloc::Palloc;
use kcore::Mm;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

/// Frames of `inner`, but `alloc` of order 0 is refused once `left` is 0 (counting down per frame): the machine's free count says the frames are there.
struct FailAfter {
    inner: Palloc,
    left: Arc<AtomicUsize>,
}

impl FrameSource for FailAfter {
    fn alloc(&mut self, order: usize) -> Option<Pfn> {
        if self
            .left
            .try_update(Ordering::SeqCst, Ordering::SeqCst, |n| n.checked_sub(1))
            .is_err()
        {
            return None;
        }
        FrameSource::alloc(&mut self.inner, order)
    }
    fn alloc_contiguous(&mut self, n: usize) -> Option<Pfn> {
        FrameSource::alloc_contiguous(&mut self.inner, n)
    }
    fn free(&mut self, pfn: Pfn, order: usize) {
        FrameSource::free(&mut self.inner, pfn, order)
    }
    fn total(&self) -> usize {
        FrameSource::total(&self.inner)
    }
    fn free_count(&self) -> usize {
        FrameSource::free_count(&self.inner)
    }
    fn has_order(&self, order: usize) -> bool {
        FrameSource::has_order(&self.inner, order)
    }
    fn audit(&self, held: &dyn Fn(Pfn) -> bool) -> Result<(), AuditError> {
        FrameSource::audit(&self.inner, held)
    }
}

const FRAMES: usize = 64;
/// Two level-0 tables and two level-1 tables are missing under a root: the range straddles a 1 GiB and a 2 MiB boundary.
const VA: u64 = 0xffff_ffd0_0000_0000 + (1 << 30) - 4096;

fn world(left: &Arc<AtomicUsize>) -> Mm<FakeMem> {
    let ranges = [(300u64, FRAMES)];
    let links: &'static mut [Link] =
        Box::leak(vec![Link::default(); FrameDb::meta_len(&ranges)].into_boxed_slice());
    let records: &'static [Record] = Box::leak(
        (0..FrameDb::meta_len(&ranges))
            .map(|_| Record::new())
            .collect::<Vec<_>>()
            .into_boxed_slice(),
    );
    let inner = Palloc::with_ranges(&ranges, links).unwrap();
    let db = FrameDb::over(
        &ranges,
        records,
        Box::new(FailAfter {
            inner,
            left: left.clone(),
        }),
    )
    .unwrap();
    Mm {
        db,
        mem: FakeMem::default(),
    }
}

#[test]
fn a_refused_frame_is_no_memory_with_nothing_built_and_every_frame_returned() {
    let left = Arc::new(AtomicUsize::new(usize::MAX));
    let probe = {
        let mut mm = world(&left);
        let t = PageTable::<Sv39>::create(&mut mm).unwrap();
        t.tables_missing(&mm, VA, 2)
    };
    assert_eq!(probe, 4, "the range needs four tables under the root");
    for k in 0..probe as usize {
        let left = Arc::new(AtomicUsize::new(usize::MAX));
        let mut mm = world(&left);
        let mut t = PageTable::<Sv39>::create(&mut mm).unwrap();
        let (free, missing) = (mm.db.free_count(), t.tables_missing(&mm, VA, 2));
        // (the allocator says the frames are there, and refuses the k+1-th)
        left.store(k, Ordering::SeqCst);
        assert_eq!(
            t.build_tables(&mut mm, VA, 2),
            Err(MapError::NoMemory),
            "refused after {k} frames"
        );
        assert_eq!(
            mm.db.free_count(),
            free,
            "refused after {k}: every frame is back"
        );
        assert_eq!(
            t.tables_missing(&mm, VA, 2),
            missing,
            "refused after {k}: nothing was built"
        );
        // (and the build that is let through builds exactly what was missing)
        left.store(usize::MAX, Ordering::SeqCst);
        assert_eq!(t.build_tables(&mut mm, VA, 2), Ok(missing));
        assert_eq!(mm.db.free_count(), free - missing as usize);
        assert_eq!(t.tables_missing(&mm, VA, 2), 0);
    }
}
