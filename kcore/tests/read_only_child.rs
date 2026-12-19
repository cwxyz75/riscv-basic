//! OD213 (9), T307: a child made from a handle without WRITE is never writable and is not charged its own size (NT charges no commit for a read-only
//! view); a SNAPSHOT still charges the hidden node it makes for the frames that node takes over, and a node that is merged into a read-only child
//! brings the charge for its frames with them (COW2: no VMO holds more frames than it is charged for). After every step the job's pages equal what
//! the VMOs are charged (`charged_pages`), and when everything is gone the job is back where it started.
mod common;
use common::FakeMem;
use kcore::aspace::{Access, AddressSpace, ChildMode, FaultError, VmoError, Vmos};
use kcore::frame::FrameDb;
use kcore::job::{JobId, Jobs, Limits, Resource};
use kcore::pagetable::{PageTable, Perms};
use kcore::Mm;

const BASE: u64 = 0xffff_ffd0_0000_0000;

fn world() -> (Mm<FakeMem>, Vmos, Jobs, JobId) {
    let mm = Mm {
        db: FrameDb::new(2000, 300),
        mem: FakeMem::default(),
    };
    let jobs = Jobs::new();
    let j = jobs.create(JobId::ROOT, Limits::UNLIMITED).unwrap();
    (mm, Vmos::new(), jobs, j)
}

fn pages(jobs: &Jobs, j: JobId) -> u64 {
    jobs.usage(j).unwrap().get(Resource::Pages)
}

fn kbytes(jobs: &Jobs, j: JobId) -> u64 {
    jobs.usage(j).unwrap().get(Resource::KernelBytes)
}

#[allow(clippy::too_many_arguments)]
fn child(
    vmos: &mut Vmos,
    jobs: &mut Jobs,
    source: u64,
    (off, len): (u64, u64),
    job: JobId,
    mode: ChildMode,
    writable: bool,
) -> u64 {
    vmos.reserve_n(2).unwrap();
    let c = vmos
        .child_prepare_as(
            jobs,
            source,
            off,
            len,
            job,
            mode,
            writable,
            vmos.host_uids(2),
        )
        .unwrap();
    vmos.child_attach(jobs, c.id, source, off, len, mode);
    c.id
}

/// The ledger's identity for one job: what the job is charged in pages is what the VMOs are charged.
fn balanced(vmos: &Vmos, jobs: &Jobs, j: JobId) {
    assert_eq!(
        pages(jobs, j),
        vmos.charged_pages(),
        "the job's pages are what the VMOs are charged"
    );
    assert!(
        vmos.frames_held() <= vmos.charged_pages(),
        "no VMO holds more frames than it is charged for"
    );
    assert_eq!(
        kbytes(jobs, j),
        vmos.index_bytes_of_job(j),
        "the job's kernel bytes are the index leaves its VMOs hold (T249)"
    );
    vmos.audit_families(false).unwrap();
}

#[test]
fn a_read_only_private_child_costs_nothing_and_cannot_be_written_committed_or_decommitted() {
    let (mut mm, mut vmos, mut jobs, j) = world();
    let src = vmos.create_in(&mut jobs, 8, j, vmos.host_uids(1)).unwrap();
    vmos.write(&mut mm, &mut jobs, src.id, 4096 + 5, b"file")
        .unwrap();
    let (p0, k0) = (pages(&jobs, j), kbytes(&jobs, j));
    let ro = child(
        &mut vmos,
        &mut jobs,
        src.id,
        (1, 2),
        j,
        ChildMode::Private,
        false,
    );
    assert_eq!(
        pages(&jobs, j),
        p0,
        "a read-only child is not charged its size"
    );
    assert_eq!(
        kbytes(&jobs, j),
        k0,
        "nor any index leaf (its record is charged with its handle's object)"
    );
    assert_eq!(vmos.charge_of(ro), Some(0));
    balanced(&vmos, &jobs, j);
    // it reads its source's pages
    let mut b = [0u8; 4];
    vmos.read(&mut mm, ro, 5, &mut b).unwrap();
    assert_eq!(&b, b"file");
    // nothing writes, commits or takes pages away from it
    assert_eq!(
        vmos.write(&mut mm, &mut jobs, ro, 0, b"x"),
        Err(VmoError::ReadOnly)
    );
    assert_eq!(
        vmos.commit(&mut mm, &mut jobs, ro, 0, 1),
        Err(VmoError::ReadOnly)
    );
    assert_eq!(
        vmos.range_begin(&mut jobs, ro, 0, 1, None),
        Err(VmoError::ReadOnly)
    );
    // a mapping's read finds the source's page or the zero frame; a write fault is refused, whatever the mapping says
    let mut a = AddressSpace::new(PageTable::new(&mut mm).unwrap());
    let vr_ro = vmos.vr(ro);
    a.map_region(&mut vmos, BASE, 2, vr_ro, 0, Perms::RW)
        .unwrap();
    let free = mm.db.free_count();
    a.handle_fault(&mut mm, &mut vmos, &mut jobs, BASE, Access::Read)
        .unwrap();
    a.handle_fault(&mut mm, &mut vmos, &mut jobs, BASE + 4096, Access::Read)
        .unwrap();
    assert_eq!(
        a.handle_fault(&mut mm, &mut vmos, &mut jobs, BASE, Access::Write),
        Err(FaultError::Denied)
    );
    assert!(
        mm.db.free_count() + 8 >= free,
        "the zero frame and page tables at most"
    );
    assert_eq!(pages(&jobs, j), p0, "the touches charged nothing");
    assert_eq!(
        vmos.committed_pages(ro),
        Some(0),
        "and gave it no page of its own"
    );
    balanced(&vmos, &jobs, j);
    // a writable child of the same range pays its whole size, as before
    let rw = child(
        &mut vmos,
        &mut jobs,
        src.id,
        (0, 2),
        j,
        ChildMode::Private,
        true,
    );
    assert_eq!(pages(&jobs, j), p0 + 2);
    balanced(&vmos, &jobs, j);
    let _ = vmos.release(&mut mm, &mut jobs, rw);
    assert_eq!(pages(&jobs, j), p0);
}

#[test]
fn a_read_only_snapshot_charges_its_hidden_node_and_a_merge_brings_the_charge() {
    let (mut mm, mut vmos, mut jobs, j) = world();
    let src = vmos.create_in(&mut jobs, 8, j, vmos.host_uids(1)).unwrap();
    for p in 0..3u64 {
        vmos.write(&mut mm, &mut jobs, src.id, p * 4096, &[p as u8 + 1])
            .unwrap();
    }
    let (p0, free0) = (pages(&jobs, j), mm.db.free_count());
    let ro = child(
        &mut vmos,
        &mut jobs,
        src.id,
        (0, 8),
        j,
        ChildMode::Snapshot,
        false,
    );
    assert_eq!(
        pages(&jobs, j),
        p0 + 3,
        "the hidden node is charged for the three frames it takes over; the read-only child for nothing"
    );
    assert_eq!(vmos.charge_of(ro), Some(0));
    balanced(&vmos, &jobs, j);
    // the source writes: its copies are paid by its own whole-size charge, and the node keeps the originals the child reads
    vmos.write(&mut mm, &mut jobs, src.id, 0, &[9]).unwrap();
    let mut b = [0u8; 1];
    vmos.read(&mut mm, ro, 0, &mut b).unwrap();
    assert_eq!(b, [1], "the child sees the page as it was");
    balanced(&vmos, &jobs, j);
    // the source goes: the node is merged into the read-only child, whose frames now bring their charge
    let _ = vmos.release(&mut mm, &mut jobs, src.id);
    vmos.drain_all(&mut mm, &mut jobs);
    assert_eq!(
        vmos.committed_pages(ro),
        Some(3),
        "the child holds the node's frames"
    );
    assert_eq!(vmos.charge_of(ro), Some(3), "and is charged for them");
    assert_eq!(pages(&jobs, j), 3);
    balanced(&vmos, &jobs, j);
    vmos.read(&mut mm, ro, 4096, &mut b).unwrap();
    assert_eq!(b, [2]);
    // a read of a page it holds no frame for, now that it is a root, maps the zero frame and takes nothing
    let mut a = AddressSpace::new(PageTable::new(&mut mm).unwrap());
    let vr_ro = vmos.vr(ro);
    a.map_region(&mut vmos, BASE, 8, vr_ro, 0, Perms::R)
        .unwrap();
    a.handle_fault(&mut mm, &mut vmos, &mut jobs, BASE + 6 * 4096, Access::Read)
        .unwrap();
    assert_eq!(vmos.committed_pages(ro), Some(3));
    // the frames it holds now are still never writable: a region that says RW gets a read-only translation of them, and a write faults
    let rw = BASE + 0x10_0000;
    a.map_region(&mut vmos, rw, 8, vr_ro, 0, Perms::RW).unwrap();
    a.handle_fault(&mut mm, &mut vmos, &mut jobs, rw, Access::Read)
        .unwrap();
    let t = a.table().translate(&mm, rw).unwrap();
    assert!(
        !t.perms.write,
        "a frame of a read-only child is mapped read-only"
    );
    assert_eq!(
        a.handle_fault(&mut mm, &mut vmos, &mut jobs, rw, Access::Write),
        Err(FaultError::Denied)
    );
    assert_eq!(
        vmos.frame_info(ro, 0).map(|f| f.1),
        Some(false),
        "it owns nothing for writing"
    );
    // a SNAPSHOT of the read-only child (from a handle without WRITE too): its frames and their charge (pages and index leaves) move to the new
    // node; twice over, nothing is left behind
    for _ in 0..2 {
        let ro2 = child(
            &mut vmos,
            &mut jobs,
            ro,
            (0, 8),
            j,
            ChildMode::Snapshot,
            false,
        );
        assert_eq!(
            vmos.charge_of(ro),
            Some(0),
            "the source's frames went to the node, and their charge with them"
        );
        assert_eq!(pages(&jobs, j), 3);
        balanced(&vmos, &jobs, j);
        let _ = vmos.release(&mut mm, &mut jobs, ro2);
        vmos.drain_all(&mut mm, &mut jobs);
        assert_eq!(vmos.charge_of(ro), Some(3), "merged back");
        balanced(&vmos, &jobs, j);
    }
    a.destroy_user(&mut mm, &mut vmos, &mut jobs);
    let _ = vmos.release(&mut mm, &mut jobs, ro);
    vmos.drain_all(&mut mm, &mut jobs);
    assert_eq!(pages(&jobs, j), 0, "everything came back");
    assert_eq!(kbytes(&jobs, j), 0, "the index leaves too");
    let _ = free0;
}
