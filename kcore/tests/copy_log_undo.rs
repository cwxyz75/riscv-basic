//! VID3: the copy log is kept by thread, and a refused write puts back what it added to its thread's run: entries it appended go (the run too, if it had none),
//! and the newest entry a copy extended is as it was. Other threads' runs are not touched. (`write_undo`'s part for the log: `LogMark`, `log_unwind`.)
mod common;
use common::FakeMem;
use kcore::aspace::{Access, AddressSpace, ChildMode, VmoError, Vmos};
use kcore::frame::FrameDb;
use kcore::job::{JobId, Jobs, Limits};
use kcore::pagetable::{PageTable, Perms};
use kcore::Mm;

const PAGE: usize = 4096;
const PAGES: u64 = 6;

/// A root of `PAGES` committed pages, a SNAPSHOT child (so that a write to the root's page copies it for the child and logs), and a store with
/// `spare` frames left.
fn family(spare: usize) -> (Mm<FakeMem>, Vmos, Jobs, u64, (AddressSpace, AddressSpace)) {
    let mut mm = Mm {
        db: FrameDb::new(4000, 200),
        mem: FakeMem::default(),
    };
    let mut vmos = Vmos::new();
    let mut jobs = Jobs::new();
    let job = jobs.create(JobId::ROOT, Limits::UNLIMITED).unwrap();
    vmos.reserve_n(2).unwrap();
    let root = vmos
        .create_in(&mut jobs, PAGES, job, vmos.host_uids(1))
        .unwrap();
    vmos.write(
        &mut mm,
        &mut jobs,
        root.id,
        0,
        &vec![1u8; PAGES as usize * PAGE],
    )
    .unwrap();
    let child = vmos
        .child_prepare(
            &mut jobs,
            root.id,
            0,
            PAGES,
            job,
            ChildMode::Snapshot,
            vmos.host_uids(2),
        )
        .unwrap();
    vmos.child_attach(&mut jobs, child.id, root.id, 0, PAGES, ChildMode::Snapshot);
    // (a space maps the root: a copy of a page it may show is logged for the thread that made it)
    let mut a = AddressSpace::new(PageTable::new(&mut mm).unwrap());
    a.set_owner_fresh(1);
    a.map_region(&mut vmos, 0x10_0000_0000, PAGES, root, 0, Perms::RW)
        .unwrap();
    // (and one maps the child and has read every page, so that each shows the root's frame)
    let mut c = AddressSpace::new(PageTable::new(&mut mm).unwrap());
    c.set_owner_fresh(2);
    c.map_region(&mut vmos, 0x20_0000_0000, PAGES, child, 0, Perms::R)
        .unwrap();
    for p in 0..PAGES {
        c.handle_fault(
            &mut mm,
            &mut vmos,
            &mut jobs,
            0x20_0000_0000 + p * PAGE as u64,
            Access::Read,
        )
        .unwrap();
    }
    // (all but `spare` frames taken by the machine's other users)
    while mm.db.free_count() > spare {
        mm.db.alloc().unwrap();
    }
    (mm, vmos, jobs, root.id, (a, c))
}

#[test]
fn a_refused_write_takes_back_its_entries_and_leaves_the_threads_run_as_it_was() {
    // (three spare frames: the first write copies page 0, the second one more and then memory runs out)
    let (mut mm, mut vmos, mut jobs, root, _space) = family(3);
    vmos.set_logger(5);
    vmos.write(&mut mm, &mut jobs, root, 0, &[2u8; PAGE])
        .unwrap();
    let before = vmos.copy_entries();
    assert_eq!(before.len(), 1, "page 0's copy is logged by thread 5");
    // (the same thread's write of the next pages: its copies extend the run's entry, then memory is gone)
    let r = vmos.write(&mut mm, &mut jobs, root, PAGE as u64, &[3u8; 5 * PAGE]);
    assert_eq!(r, Err(VmoError::NoMemory));
    assert_eq!(vmos.copy_entries(), before, "thread 5's run is as it was");
    assert_eq!(vmos.audit_families(true), Ok(()));
    // (another thread's refused write leaves no run of its own behind)
    vmos.set_logger(9);
    let r = vmos.write(&mut mm, &mut jobs, root, PAGE as u64, &[3u8; 5 * PAGE]);
    assert_eq!(r, Err(VmoError::NoMemory));
    assert!(
        !vmos.has_copies_of(9),
        "no run for a thread whose write was refused"
    );
    assert_eq!(vmos.copy_log_threads(), 1);
    assert_eq!(vmos.copy_entries(), before, "thread 5's run is not touched");
    assert_eq!(vmos.take_copy(5).map(|(_, f, c)| (f, c)), Some((0, 1)));
}
