//! T307 B (V2), the allocation half of `vmo_write`'s all or nothing: a write is run with its N-th allocation made to fail, for N = 1, 2, ...
//! until it completes without reaching it. The write is to a member of a SNAPSHOT family whose pages are partly taken over (in index leaves
//! the member does not have yet: step 3 makes them) and partly copied (step 2), so the failure lands in every step that can fail. Each
//! refusal must be `NoMemory` and leave the free frames, the job's pages and kernel bytes, every VMO's charge and committed pages, and the
//! frame every page shows exactly as before; the family audit holds; the same write with memory then succeeds and reads back.
use kcore::aspace::{ChildMode, VmoError, Vmos};
use kcore::frame::FrameDb;
use kcore::job::{JobId, Jobs, Limits, Resource};
use kcore::Mm;
use std::alloc::{GlobalAlloc, Layout, System};

mod common;
use common::{FakeMem, EXEMPT};

thread_local! {
    static COUNT: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    static FAIL_AT: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

fn should_fail() -> bool {
    if EXEMPT.load(std::sync::atomic::Ordering::Relaxed) != 0 {
        return false;
    }
    let at = FAIL_AT.with(|f| f.get());
    if at == 0 {
        return false;
    }
    let c = COUNT.with(|c| {
        c.set(c.get() + 1);
        c.get()
    });
    c == at
}

struct Failing;
// SAFETY: every method forwards to the system allocator, or returns null (which the contract allows) for the one allocation chosen to fail.
unsafe impl GlobalAlloc for Failing {
    unsafe fn alloc(&self, l: Layout) -> *mut u8 {
        if should_fail() {
            return std::ptr::null_mut();
        }
        System.alloc(l)
    }
    unsafe fn dealloc(&self, p: *mut u8, l: Layout) {
        System.dealloc(p, l)
    }
    unsafe fn realloc(&self, p: *mut u8, l: Layout, n: usize) -> *mut u8 {
        if should_fail() {
            return std::ptr::null_mut();
        }
        System.realloc(p, l, n)
    }
}
#[global_allocator]
static A: Failing = Failing;

const PAGES: u64 = 130;

struct World {
    mm: Mm<FakeMem>,
    vmos: Vmos,
    jobs: Jobs,
    j: JobId,
    ids: [u64; 2],
}

/// A source of 130 pages, all written; a SNAPSHOT of it; the source then writes pages 64 to 129 again, so the snapshot's view of those pages is
/// seen by nobody else (a write takes them over) and the rest is shared (a write copies them). The snapshot's own index is empty.
fn world() -> World {
    let mut mm = Mm {
        db: FrameDb::new(2000, 600),
        mem: FakeMem::default(),
    };
    let mut vmos = Vmos::new();
    let mut jobs = Jobs::new();
    let j = jobs.create(JobId::ROOT, Limits::UNLIMITED).unwrap();
    let src = vmos
        .create_in(&mut jobs, PAGES, j, vmos.host_uids(1))
        .unwrap();
    vmos.commit(&mut mm, &mut jobs, src.id, 0, PAGES).unwrap();
    vmos.reserve_n(2).unwrap();
    let snap = vmos
        .child_prepare(
            &mut jobs,
            src.id,
            0,
            PAGES,
            j,
            ChildMode::Snapshot,
            vmos.host_uids(2),
        )
        .unwrap();
    vmos.child_attach(&mut jobs, snap.id, src.id, 0, PAGES, ChildMode::Snapshot);
    vmos.write(&mut mm, &mut jobs, src.id, 64 * 4096, &[3u8; 66 * 4096])
        .unwrap();
    // (a PRIVATE child of the snapshot: a copy into the snapshot is then logged, since the child may map the older page)
    vmos.reserve_n(1).unwrap();
    let below = vmos
        .child_prepare(
            &mut jobs,
            snap.id,
            0,
            PAGES,
            j,
            ChildMode::Private,
            vmos.host_uids(2),
        )
        .unwrap();
    vmos.child_attach(&mut jobs, below.id, snap.id, 0, PAGES, ChildMode::Private);
    while vmos.take_copy_of(0).is_some() {}
    World {
        mm,
        vmos,
        jobs,
        j,
        ids: [src.id, snap.id],
    }
}

#[allow(clippy::type_complexity)]
fn state(
    w: &World,
) -> (
    bool,
    usize,
    u64,
    u64,
    Vec<(Option<u64>, Option<u64>, Vec<Option<(u64, bool)>>)>,
) {
    let u = w.jobs.usage(w.j).unwrap();
    (
        // (the copy log too: a refused write owes no invalidation)
        w.vmos.has_copies(),
        w.mm.db.free_count(),
        u.get(Resource::Pages),
        u.get(Resource::KernelBytes),
        w.ids
            .iter()
            .map(|&id| {
                (
                    w.vmos.charge_of(id),
                    w.vmos.committed_pages(id),
                    (0..PAGES).map(|p| w.vmos.frame_info(id, p)).collect(),
                )
            })
            .collect(),
    )
}

#[test]
fn a_write_refused_by_any_allocation_changes_nothing() {
    // pages 58 to 129 of the snapshot: 58 to 63 copied (into the leaf of chunk 0, which step 2 makes, and logged), 64 to 129 taken over (into the
    // leaves of chunks 1 and 2, which step 3 makes: a failure at the second undoes the first)
    let (off, len) = (58 * 4096u64, 72 * 4096usize);
    let data = vec![9u8; len];
    let mut refusals = 0;
    for n in 1.. {
        let mut w = world();
        let before = state(&w);
        COUNT.with(|c| c.set(0));
        FAIL_AT.with(|f| f.set(n));
        let snap = w.ids[1];
        let r = w.vmos.write(&mut w.mm, &mut w.jobs, snap, off, &data);
        FAIL_AT.with(|f| f.set(0));
        let reached = COUNT.with(|c| c.get()) >= n;
        match r {
            Err(VmoError::NoMemory) => {
                refusals += 1;
                assert_eq!(
                    state(&w),
                    before,
                    "allocation {n}: a refused write changed something"
                );
                w.vmos.audit_families(false).unwrap();
                w.vmos
                    .write(&mut w.mm, &mut w.jobs, snap, off, &data)
                    .unwrap();
            }
            Ok(()) => assert!(
                !reached,
                "allocation {n} failed and the write still succeeded"
            ),
            Err(e) => panic!("allocation {n}: {e:?}"),
        }
        let mut back = vec![0u8; len];
        w.vmos.read(&mut w.mm, snap, off, &mut back).unwrap();
        assert_eq!(back, data, "allocation {n}");
        w.vmos.audit_families(false).unwrap();
        assert_eq!(
            w.jobs.usage(w.j).unwrap().get(Resource::KernelBytes),
            w.vmos.index_bytes_of_job(w.j),
            "allocation {n}: the index leaves are charged exactly"
        );
        if !reached {
            break;
        }
    }
    assert!(
        refusals >= 3,
        "the sweep reached the plan, the copies and the leaves ({refusals} refusals)"
    );
}
