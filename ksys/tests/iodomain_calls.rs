//! The device-domain calls on the host (IOMMU6; IOMMU-SPEC 4, 5.3, 7.4 and the amendment of 2026-11-26): `iodomain_create`,
//! `iodomain_map`, `iodomain_unmap`, `iodomain_destroy`, `iodomain_fault_read`, `vmo_create_dma_in` and `job_set_io_limits`, with the
//! error rows of 4.2 to 4.7 in order, the rights split, and what a device reaches checked on the simulated IOMMU of `iommucore::sim`
//! (the independent half of the oracle: its own walker and caches, which only the invalidation commands drop).
use abi::iodomain as io;
use abi::rights::Rights;
use abi::rights::{DomainRights, JobRights, VmoRights};
use abi::signals;
use abi::status::Status;
use abi::syscall as nr;
use abi::Handle;
use kcore::iodomain::RANGE_STEP;
use kcore::ipc;
use kcore::job::{JobId, Resource, UNLIMITED};
use kcore::pagetable::PhysMem;
use ksys::iodomain as kio;

mod common;
use common::iohost::*;
use common::*;

const RW: u64 = io::READ | io::WRITE;
const NONE: u64 = UNLIMITED;

#[test]
fn a_driver_maps_what_it_holds_and_the_device_reaches_exactly_that() {
    let mem = IoMem::default();
    let mut h = Host::new(&mem);
    let res = h.resource();
    let sup = h.domain(res, 5);
    let drv = h.narrow(sup, Rights::IODOMAIN_DRIVER);
    let v = h.dma(res, 4);
    let iova = h.map(drv, v, 1, 2, RW);
    let f = h.frames(v, 1, 2);
    assert!(h.reaches(5, iova, &f));
    assert!(h.blocked(5, iova + 2 * 4096, 1), "nothing past the range");
    assert!(h.blocked(6, iova, 2), "another device reaches nothing");
    assert_eq!(h.io_used(JobId::ROOT), 2);
    // a device write lands in the frame
    assert!(h.sim.write(5, iova + 8, 0xabcd).is_ok());
    h.ok(nr::IODOMAIN_UNMAP, [drv, iova, 2, 0, 0, 0]);
    assert!(h.blocked(5, iova, 2), "unmap stops the device");
    assert_eq!(h.io_used(JobId::ROOT), 0);
    // the same page twice, read-only, in one domain: two mappings, both charged
    let a = h.map(drv, v, 0, 1, io::READ);
    let b = h.map(drv, v, 0, 1, io::READ);
    assert_ne!(a, b);
    assert_eq!(h.io_used(JobId::ROOT), 2);
    assert!(
        h.sim.write(5, a, 1).is_err(),
        "a read mapping is not writable"
    );
    assert!(h.timeouts.is_empty());
}

/// ODV4 (H8, owner answer 3): a map of 64 pages takes the unit's lock (`IOMMU`) exactly once, to submit its invalidation and fence, and so does an unmap; the
/// fence is waited for with **no lock** (`IoEnv::fence_seen`), here against a model IOMMU that completes a fence only at every 50th look. Negative control:
/// `--features fault-fence-look-locked` (each look under the unit's lock again, as the wait was before): about 50 takes, and this fails.
#[test]
fn a_map_and_an_unmap_take_the_unit_once_and_wait_with_no_lock() {
    let mem = IoMem::default();
    let mut h = Host::new(&mem);
    let res = h.resource();
    let sup = h.domain(res, 5);
    let drv = h.narrow(sup, Rights::IODOMAIN_DRIVER);
    let v = h.dma(res, 64);
    // (the device runs the queue only at a look: the model IOMMU)
    h.stall = true;
    h.fence_looks = 0;
    h.fence_every = Some(50);
    let takes = h.unit_takes;
    let iova = h.map(drv, v, 0, 64, RW);
    let (map_takes, map_looks) = (h.unit_takes - takes, h.fence_looks);
    h.fence_looks = 0;
    h.ok(nr::IODOMAIN_UNMAP, [drv, iova, 64, 0, 0, 0]);
    let (unmap_takes, unmap_looks) = (h.unit_takes - takes - map_takes, h.fence_looks);
    h.fence_every = None;
    h.stall = false;
    assert_eq!(
        map_takes, 1,
        "a map of 64 pages takes IOMMU once (to submit), {map_looks} looks at its fence"
    );
    assert_eq!(
        unmap_takes, 1,
        "an unmap takes IOMMU once (to submit), {unmap_looks} looks at its fence"
    );
    assert_eq!(
        (map_looks, unmap_looks),
        (50, 50),
        "the fence's looks, each with no lock"
    );
    // and the mapping was what it should have been, and is gone
    assert!(h.blocked(5, iova, 64), "unmap stops the device");
    assert!(h.timeouts.is_empty());
    let f = h.frames(v, 0, 64);
    let again = h.map(drv, v, 0, 64, RW);
    assert!(h.reaches(5, again, &f), "a map reaches its frames");
    // the administrative calls (owner answer 8): a create takes the unit twice (the reservation, then the context and its fence), a destroy twice (its
    // step 1, then its completion's soft-context id, slot and index)
    let takes = h.unit_takes;
    let d2 = h.domain(res, 7);
    assert_eq!(h.unit_takes - takes, 2, "iodomain_create takes IOMMU twice");
    let takes = h.unit_takes;
    h.ok(nr::IODOMAIN_DESTROY, [d2, 0, 0, 0, 0, 0]);
    assert_eq!(
        h.unit_takes - takes,
        2,
        "iodomain_destroy takes IOMMU twice"
    );
}

#[test]
fn iodomain_create_rows() {
    let mem = IoMem::default();
    let mut h = Host::new(&mem);
    let res = h.resource();
    let v = h.dma(res, 1);
    let job_ro = h.root_job(Rights::INSPECT);
    let c = nr::IODOMAIN_CREATE;
    assert_eq!(h.err(c, [0x999, 1, 0, 0, 0, 0]), Status::BadHandle);
    assert_eq!(h.err(c, [v, 1, 0, 0, 0, 0]), Status::WrongType);
    assert_eq!(h.err(c, [res, 1, v, 0, 0, 0]), Status::WrongType, "job");
    let weak = h.narrow(res, Rights::DUPLICATE);
    assert_eq!(h.err(c, [weak, 1, 0, 0, 0, 0]), Status::AccessDenied);
    assert_eq!(
        h.err(c, [res, 1, job_ro, 0, 0, 0]),
        Status::AccessDenied,
        "job without MANAGE"
    );
    // the kinds rank across the handles: a BAD_HANDLE job beats a WRONG_TYPE resource, a WRONG_TYPE job beats a weak resource
    assert_eq!(h.err(c, [v, 1, 0x999, 0, 0, 0]), Status::BadHandle);
    assert_eq!(h.err(c, [weak, 1, v, 0, 0, 0]), Status::WrongType);
    assert_eq!(
        h.err(c, [weak, 999, v, 0, 0, 0]),
        Status::WrongType,
        "handles before the id"
    );
    for bad in [64, 1 << 32, u64::MAX] {
        assert_eq!(
            h.err(c, [res, bad, 0, 0, 0, 0]),
            Status::InvalidArgs,
            "{bad}"
        );
    }
    let d = h.domain(res, 1);
    assert_eq!(
        h.err(c, [res, 1, 0, 0, 0, 0]),
        Status::BadState,
        "a live domain"
    );
    assert_eq!(
        h.err(c, [res, 64, 0, 0, 0, 0]),
        Status::InvalidArgs,
        "INVALID_ARGS before BAD_STATE"
    );
    // the handle carries every domain right
    let e = h.w.handles.get(Handle(d)).unwrap();
    assert_eq!(e.rights, Rights::IODOMAIN);
    assert!(!e.rights.contains(Rights::MANAGE));
    // NO_MEMORY: a job with too few kernel bytes; the device stays as it was, and nothing is charged
    let poor = h.child_job([NONE, NONE, 1, NONE, NONE, NONE]);
    let pj = h.job_of(poor);
    let before = h.kernel_bytes(pj);
    assert_eq!(h.err(c, [res, 2, poor, 0, 0, 0]), Status::Quota);
    assert_eq!(h.kernel_bytes(pj), before);
    assert!(h.blocked(2, 0x10_0000, 1));
    h.domain(res, 2);
    // a destroyed domain's device may be claimed again
    h.ok(nr::IODOMAIN_DESTROY, [d, 0, 0, 0, 0, 0]);
    h.domain(res, 1);
}

#[test]
fn a_domain_charges_its_job_and_gives_it_all_back() {
    let mem = IoMem::default();
    let mut h = Host::new(&mem);
    let res = h.resource();
    let job = h.child_job([NONE; 6]);
    let j = h.job_of(job);
    let base = h.kernel_bytes(j);
    let free = h.w.mm.db.free_count();
    let d = h.ok(nr::IODOMAIN_CREATE, [res, 7, job, 0, 0, 0]).0.unwrap();
    assert!(h.kernel_bytes(j) > base, "the domain's job pays");
    let v = h
        .ok(nr::VMO_CREATE_DMA_IN, [res, 8, job, 0, 0, 0])
        .0
        .unwrap();
    for _ in 0..3 {
        h.map(d, v, 0, 8, RW);
    }
    assert_eq!(h.io_used(j), 24);
    assert_eq!(h.io_used(JobId::ROOT), 24, "and every ancestor");
    h.close(d);
    assert_eq!(h.io_used(j), 0);
    h.close(v);
    h.close(job);
    assert_eq!(h.w.mm.db.free_count(), free, "every frame is back");
    assert!(h.timeouts.is_empty());
}

/// T255 (OD216, OD215's leftover): the IOMMU's frames are inside the machine's commit. A domain's root and MSI table and its page tables are its
/// job's kernel frames (`Jobs::io_frames`, inside `kernel_frames`); its interrupt files and the directory's pages are the kernel's own charge
/// (`Own::Io`). After every call the frames the IOMMU holds (the database's count, less the DMA VMO's) are no more than both charges, the
/// commit counts them, and when the domain is gone only the directory pages it linked are still held and charged. A map whose tables the
/// commit cannot back is NO_MEMORY with nothing changed.
#[test]
fn the_iommus_frames_are_inside_the_commit() {
    use kcore::job::Own;
    let mem = IoMem::default();
    let mut h = Host::new(&mem);
    let res = h.resource();
    let job = h.child_job([NONE; 6]);
    let j = h.job_of(job);
    let free = h.w.mm.db.free_count() as u64;
    let v = h
        .ok(nr::VMO_CREATE_DMA_IN, [res, 600, job, 0, 0, 0])
        .0
        .unwrap();
    let vmo_frames = free - h.w.mm.db.free_count() as u64;
    let held = |h: &Host<'_>| free - vmo_frames - h.w.mm.db.free_count() as u64;
    let charged = |h: &Host<'_>| h.w.jobs.io_frames() + h.w.jobs.own(Own::Io);
    let vmo_bytes = h.kernel_bytes(j);
    let d = h
        .ok(nr::IODOMAIN_CREATE, [res, 21, job, 0, 0, 0])
        .0
        .unwrap();
    assert_eq!(
        h.w.jobs.io_frames(),
        kcore::iodomain::DOMAIN_FRAMES,
        "the root and the MSI table, paid by the job"
    );
    assert!(
        held(&h) <= charged(&h),
        "{} held, {} charged",
        held(&h),
        charged(&h)
    );
    h.map(d, v, 0, 600, RW);
    assert!(
        held(&h) <= charged(&h),
        "{} held, {} charged",
        held(&h),
        charged(&h)
    );
    assert!(
        h.w.jobs.io_frames() > kcore::iodomain::DOMAIN_FRAMES,
        "its tables too"
    );
    let (x, _) = h.grant(d, 3);
    assert!(
        h.w.jobs.own(Own::Io) >= 1,
        "an interrupt file's frame, the kernel's own"
    );
    assert!(
        held(&h) <= charged(&h),
        "{} held, {} charged",
        held(&h),
        charged(&h)
    );
    // a commit with no room for a map's tables: NO_MEMORY, nothing moves
    let before = (
        h.w.jobs.committed(),
        h.io_used(j),
        h.kernel_bytes(j),
        held(&h),
    );
    let c = h.w.jobs.committed();
    h.w.jobs.set_commit_limit(c);
    assert_eq!(
        h.err(nr::IODOMAIN_MAP, [d, v, 0, 8, RW, 0]),
        Status::NoMemory
    );
    assert_eq!(
        (
            h.w.jobs.committed(),
            h.io_used(j),
            h.kernel_bytes(j),
            held(&h)
        ),
        before
    );
    h.w.jobs.set_commit_limit(UNLIMITED);
    h.close(x);
    h.close(d);
    assert_eq!(
        h.w.jobs.io_frames(),
        0,
        "the job's IOMMU frames all given back"
    );
    assert_eq!(
        h.kernel_bytes(j),
        vmo_bytes,
        "the domain's records given back"
    );
    assert_eq!(
        h.w.jobs.own(Own::Io),
        held(&h),
        "what the kernel still holds is the directory's pages, and exactly that is charged"
    );
    h.close(v);
    h.close(job);
    assert!(h.timeouts.is_empty());
}

#[test]
fn iodomain_map_rows() {
    let mem = IoMem::default();
    let mut h = Host::new(&mem);
    let res = h.resource();
    let d = h.domain(res, 3);
    let v = h.dma(res, 4);
    let plain = h.ok(nr::VMO_CREATE, [4, 0, 0, 0, 0, 0]).0.unwrap();
    let m = nr::IODOMAIN_MAP;
    assert_eq!(h.err(m, [0x999, v, 0, 1, RW, 0]), Status::BadHandle);
    assert_eq!(h.err(m, [d, 0x999, 0, 1, RW, 0]), Status::BadHandle);
    assert_eq!(h.err(m, [v, v, 0, 1, RW, 0]), Status::WrongType, "domain");
    assert_eq!(h.err(m, [d, d, 0, 1, RW, 0]), Status::WrongType, "vmo");
    assert_eq!(
        h.err(m, [d, plain, 0, 1, RW, 0]),
        Status::WrongType,
        "not a DMA VMO"
    );
    // a BAD_HANDLE VMO beats a WRONG_TYPE domain
    assert_eq!(h.err(m, [v, 0x999, 0, 1, RW, 0]), Status::BadHandle);
    let no_map = h.narrow(d, Rights(Rights::IODOMAIN.0 & !DomainRights::IO_MAP.bits()));
    assert_eq!(h.err(m, [no_map, v, 0, 1, RW, 0]), Status::AccessDenied);
    let no_dma = h.narrow(v, Rights(Rights::READ.0 | Rights::WRITE.0));
    assert_eq!(
        h.err(m, [d, no_dma, 0, 1, io::READ, 0]),
        Status::AccessDenied
    );
    let ro = h.narrow(v, Rights(Rights::READ.0 | VmoRights::DMA.bits()));
    assert_eq!(
        h.err(m, [d, ro, 0, 1, RW, 0]),
        Status::AccessDenied,
        "IO4: wider than the handle"
    );
    let wo = h.narrow(v, Rights(Rights::WRITE.0 | VmoRights::DMA.bits()));
    assert_eq!(
        h.err(m, [d, wo, 0, 1, io::READ, 0]),
        Status::AccessDenied,
        "READ is needed"
    );
    // a WRONG_TYPE VMO beats a domain without IO_MAP
    assert_eq!(h.err(m, [no_map, plain, 0, 1, RW, 0]), Status::WrongType);
    assert_eq!(
        h.err(m, [no_map, v, 0, 0, RW, 0]),
        Status::AccessDenied,
        "rights before arguments"
    );
    for (off, pages, acc) in [
        (0, 0, RW),
        (100, 1, RW),
        (0, 5, RW),
        (4 * 4096, 1, RW),
        (3 * 4096, 2, RW),
        (0, u64::MAX, RW),
        (!0xfff_u64, 1, RW),
        (0, 1, 4 | RW),
        (0, 1, io::WRITE),
        (0, 1, 0),
    ] {
        assert_eq!(
            h.err(m, [d, v, off, pages, acc, 0]),
            Status::InvalidArgs,
            "{off} {pages} {acc}"
        );
    }
    // a read-only handle maps for reading
    let iova = h.map(d, ro, 0, 1, io::READ);
    assert!(h.sim.read(3, iova).is_ok());
    // NO_MEMORY: the job's limit on I/O-mapped pages (5.3); nothing is left charged or mapped
    let job = h.child_job([NONE; 6]);
    let j = h.job_of(job);
    assert_eq!(h.set_io_limits(job, 3, NONE), Status::Ok);
    let jd = h.ok(nr::IODOMAIN_CREATE, [res, 4, job, 0, 0, 0]).0.unwrap();
    let kb = h.kernel_bytes(j);
    assert_eq!(h.err(m, [jd, v, 0, 4, RW, 0]), Status::Quota);
    assert_eq!((h.io_used(j), h.kernel_bytes(j)), (0, kb));
    let a = h.map(jd, v, 0, 3, RW);
    assert_eq!(
        h.err(m, [jd, v, 0, 1, RW, 0]),
        Status::Quota,
        "the limit is reached"
    );
    h.ok(nr::IODOMAIN_UNMAP, [jd, a, 3, 0, 0, 0]);
    h.map(jd, v, 0, 1, RW);
    // BAD_STATE: the domain was destroyed (after INVALID_ARGS)
    h.ok(nr::IODOMAIN_DESTROY, [d, 0, 0, 0, 0, 0]);
    assert_eq!(h.err(m, [d, v, 0, 0, RW, 0]), Status::InvalidArgs);
    assert_eq!(h.err(m, [d, v, 0, 1, RW, 0]), Status::BadState);
    let drv = h.narrow(d, Rights::IODOMAIN_DRIVER);
    assert_eq!(
        h.err(m, [drv, v, 0, 1, RW, 0]),
        Status::BadState,
        "on every handle"
    );
    assert!(h.blocked(3, iova, 1), "the destruction removed the mapping");
}

#[test]
fn iodomain_unmap_rows() {
    let mem = IoMem::default();
    let mut h = Host::new(&mem);
    let res = h.resource();
    let d = h.domain(res, 9);
    let v = h.dma(res, 4);
    let iova = h.map(d, v, 0, 4, RW);
    let u = nr::IODOMAIN_UNMAP;
    assert_eq!(h.err(u, [0x999, iova, 4, 0, 0, 0]), Status::BadHandle);
    assert_eq!(h.err(u, [v, iova, 4, 0, 0, 0]), Status::WrongType);
    let no_unmap = h.narrow(
        d,
        Rights(Rights::IODOMAIN.0 & !DomainRights::IO_UNMAP.bits()),
    );
    assert_eq!(h.err(u, [no_unmap, iova, 4, 0, 0, 0]), Status::AccessDenied);
    // not exactly a live mapping: a mapping is not split or merged
    for (at, pages) in [
        (iova, 0),
        (iova + 1, 4),
        (iova, 3),
        (iova, 5),
        (iova + 4096, 3),
        (iova + 4096 * 64, 1),
        (0, 1),
        (!0xfff_u64, 1),
        (iova, u64::MAX),
    ] {
        assert_eq!(
            h.err(u, [d, at, pages, 0, 0, 0]),
            Status::InvalidArgs,
            "{at:#x} {pages}"
        );
    }
    let f = h.frames(v, 0, 4);
    assert!(h.reaches(9, iova, &f), "a refused unmap changes nothing");
    h.ok(u, [d, iova, 4, 0, 0, 0]);
    assert_eq!(
        h.err(u, [d, iova, 4, 0, 0, 0]),
        Status::InvalidArgs,
        "twice"
    );
    let again = h.map(d, v, 0, 4, RW);
    h.ok(nr::IODOMAIN_DESTROY, [d, 0, 0, 0, 0, 0]);
    // (OD171: a destroyed domain is BAD_STATE, before the mapping and the arguments are looked at)
    assert_eq!(h.err(u, [d, again, 4, 0, 0, 0]), Status::BadState);
    assert_eq!(h.err(u, [d, again, 0, 0, 0, 0]), Status::BadState);
    assert_eq!(h.err(u, [d, 1, 4, 0, 0, 0]), Status::BadState);
    assert_eq!(
        h.err(u, [no_unmap, again, 4, 0, 0, 0]),
        Status::AccessDenied,
        "ACCESS_DENIED before BAD_STATE"
    );
}

#[test]
fn each_domain_right_allows_its_call_alone() {
    let mem = IoMem::default();
    let mut h = Host::new(&mem);
    let res = h.resource();
    let d = h.domain(res, 11);
    let v = h.dma(res, 2);
    let only = |h: &mut Host<'_>, r: Rights| h.narrow(d, r);
    let map_only = only(&mut h, DomainRights::IO_MAP.rights());
    let unmap_only = only(&mut h, DomainRights::IO_UNMAP.rights());
    let destroy_only = only(&mut h, DomainRights::IO_DESTROY.rights());
    let inspect_only = only(&mut h, Rights::INSPECT);
    let iova = h.map(map_only, v, 0, 1, RW);
    for x in [unmap_only, destroy_only, inspect_only] {
        assert_eq!(
            h.err(nr::IODOMAIN_MAP, [x, v, 0, 1, RW, 0]),
            Status::AccessDenied
        );
    }
    for x in [map_only, destroy_only, inspect_only] {
        assert_eq!(
            h.err(nr::IODOMAIN_UNMAP, [x, iova, 1, 0, 0, 0]),
            Status::AccessDenied
        );
        assert_eq!(
            h.err(nr::IODOMAIN_UNMAP, [x, 0, 0, 0, 0, 0]),
            Status::AccessDenied
        );
    }
    for x in [map_only, unmap_only, inspect_only] {
        assert_eq!(
            h.err(nr::IODOMAIN_DESTROY, [x, 0, 0, 0, 0, 0]),
            Status::AccessDenied
        );
    }
    for x in [map_only, unmap_only, destroy_only] {
        assert_eq!(
            h.err(nr::IODOMAIN_FAULT_READ, [x, 0, 0, 0, 0, 0]),
            Status::AccessDenied
        );
    }
    assert_eq!(
        h.err(nr::IODOMAIN_FAULT_READ, [inspect_only, 0, 0, 0, 0, 0]),
        Status::ShouldWait
    );
    h.ok(nr::IODOMAIN_UNMAP, [unmap_only, iova, 1, 0, 0, 0]);
    // the driver's duplicate cannot be widened, passed on or duplicated (it lacks DUPLICATE)
    let drv = h.narrow(d, Rights::IODOMAIN_DRIVER);
    assert_eq!(
        h.err(
            nr::HANDLE_DUPLICATE,
            [drv, u64::from(Rights::IODOMAIN.0), 0, 0, 0, 0]
        ),
        Status::AccessDenied
    );
    assert_eq!(
        h.err(
            nr::HANDLE_DUPLICATE,
            [drv, u64::from(Rights::IODOMAIN_DRIVER.0), 0, 0, 0, 0]
        ),
        Status::AccessDenied
    );
    // the other domain calls refuse a non-domain with WRONG_TYPE
    for n in [nr::IODOMAIN_DESTROY, nr::IODOMAIN_FAULT_READ] {
        assert_eq!(h.err(n, [v, 0, 0, 0, 0, 0]), Status::WrongType);
        assert_eq!(h.err(n, [0x999, 0, 0, 0, 0, 0]), Status::BadHandle);
    }
    h.ok(nr::IODOMAIN_DESTROY, [destroy_only, 0, 0, 0, 0, 0]);
}

#[test]
fn destroy_quarantines_the_device_and_a_second_destroy_does_nothing() {
    let mem = IoMem::default();
    let mut h = Host::new(&mem);
    let res = h.resource();
    let d = h.domain(res, 12);
    let v = h.dma(res, 3);
    let iova = h.map(d, v, 0, 3, RW);
    let id = h.vmo_id(v);
    h.close(v);
    assert!(
        h.w.vmos.pages(id).is_some(),
        "the mapping holds the VMO (5.1)"
    );
    let free = h.w.mm.db.free_count();
    h.ok(nr::IODOMAIN_DESTROY, [d, 0, 0, 0, 0, 0]);
    assert!(h.blocked(12, iova, 3));
    assert!(
        h.w.vmos.pages(id).is_none(),
        "the last hold went with the destruction"
    );
    assert!(
        h.w.mm.db.free_count() > free,
        "the VMO's frames and the tables are freed"
    );
    h.ok(nr::IODOMAIN_DESTROY, [d, 0, 0, 0, 0, 0]);
    assert_eq!(
        h.err(nr::IODOMAIN_FAULT_READ, [d, 0, 0, 0, 0, 0]),
        Status::ShouldWait
    );
    h.close(d);
    assert!(h.timeouts.is_empty());
}

#[test]
fn closing_the_last_handle_destroys_the_domain() {
    let mem = IoMem::default();
    let mut h = Host::new(&mem);
    let res = h.resource();
    let job = h.child_job([NONE; 6]);
    let free = h.w.mm.db.free_count(); // (after the job: its limits are poked into a user page)
    let j = h.job_of(job);
    let kb = h.kernel_bytes(j);
    let d = h
        .ok(nr::IODOMAIN_CREATE, [res, 13, job, 0, 0, 0])
        .0
        .unwrap();
    let drv = h.narrow(d, Rights::IODOMAIN_DRIVER);
    let v = h.dma(res, 2);
    let iova = h.map(drv, v, 0, 2, RW);
    h.close(d);
    let f = h.frames(v, 0, 2);
    assert!(h.reaches(13, iova, &f), "the driver's handle keeps it");
    h.close(drv);
    assert!(h.blocked(13, iova, 2));
    assert_eq!(h.kernel_bytes(j), kb, "the domain's charges are credited");
    h.close(v);
    h.close(job);
    assert_eq!(h.w.mm.db.free_count(), free);
    // the device can be claimed again
    let d2 = h.domain(res, 13);
    h.close(d2);
}

#[test]
fn maps_and_unmaps_far_larger_than_a_step() {
    let mem = IoMem::default();
    let mut h = Host::new(&mem);
    let res = h.resource();
    let d = h.domain(res, 14);
    let n = 3 * kcore::iodomain::RANGE_STEP + 17;
    let v = h.dma(res, n);
    let iova = h.map(d, v, 0, n, RW);
    let f = h.frames(v, 0, n);
    assert!(h.reaches(14, iova, &f));
    let b = h.map(d, v, 5, n - 5, io::READ);
    let g = h.frames(v, 5, n - 5);
    assert!(h.reaches(14, b, &g));
    h.ok(nr::IODOMAIN_UNMAP, [d, iova, n, 0, 0, 0]);
    assert!(h.blocked(14, iova, n));
    assert!(h.reaches(14, b, &g), "the other mapping stays");
    assert_eq!(h.io_used(JobId::ROOT), n - 5);
    h.close(d);
    assert_eq!(h.io_used(JobId::ROOT), 0);
}

#[test]
fn vmo_create_dma_in_rows() {
    let mem = IoMem::default();
    let mut h = Host::new(&mem);
    let res = h.resource();
    let plain = h.ok(nr::VMO_CREATE, [1, 0, 0, 0, 0, 0]).0.unwrap();
    let job_ro = h.root_job(Rights::INSPECT);
    let c = nr::VMO_CREATE_DMA_IN;
    assert_eq!(h.err(c, [0x999, 1, 0, 0, 0, 0]), Status::BadHandle);
    assert_eq!(h.err(c, [res, 1, 0x999, 0, 0, 0]), Status::BadHandle);
    assert_eq!(h.err(c, [plain, 1, 0, 0, 0, 0]), Status::WrongType);
    assert_eq!(h.err(c, [res, 1, plain, 0, 0, 0]), Status::WrongType);
    let weak = h.narrow(res, Rights::DUPLICATE);
    assert_eq!(h.err(c, [weak, 1, 0, 0, 0, 0]), Status::AccessDenied);
    assert_eq!(h.err(c, [res, 1, job_ro, 0, 0, 0]), Status::AccessDenied);
    assert_eq!(
        h.err(c, [weak, 1, plain, 0, 0, 0]),
        Status::WrongType,
        "ranked across handles"
    );
    assert_eq!(
        h.err(c, [weak, 0, 0, 0, 0, 0]),
        Status::AccessDenied,
        "handles before arguments"
    );
    assert_eq!(h.err(c, [res, 0, 0, 0, 0, 0]), Status::InvalidArgs);
    h.w.vmos.set_dma_total_cap(300);
    assert_eq!(
        h.err(c, [res, 301, 0, 0, 0, 0]),
        Status::InvalidArgs,
        "past the backstop"
    );
    assert_eq!(h.err(c, [res, u64::MAX, 0, 0, 0, 0]), Status::InvalidArgs);
    // NO_MEMORY: the job's pages, and nothing stays charged
    let poor = h.child_job([NONE, NONE, 10, NONE, NONE, NONE]);
    let pj = h.job_of(poor);
    let used = h.w.jobs.usage(pj).unwrap();
    assert_eq!(h.err(c, [res, 11, poor, 0, 0, 0]), Status::Quota);
    assert_eq!(h.w.jobs.usage(pj).unwrap(), used);
    // NO_MEMORY: the frames run out part way (more than a step's worth in); every frame taken is given back. (Under Miri the pool is
    // first cut to a step's worth and a few, held here and given back after: zeroing the host's two thousand frames word by word through the
    // fake machine's maps took over an hour there, and the soak's Miri piece hit its cap in this test.)
    let held: Vec<_> = if cfg!(miri) {
        let keep = RANGE_STEP as usize + 8;
        let n = h.w.mm.db.free_count().saturating_sub(keep);
        (0..n).map(|_| h.w.mm.db.alloc().unwrap()).collect()
    } else {
        Vec::new()
    };
    let free = h.w.mm.db.free_count() as u64;
    assert!(free > RANGE_STEP, "more than a step's worth of frames");
    h.w.vmos.set_dma_total_cap(free + 100);
    assert_eq!(h.err(c, [res, free + 1, 0, 0, 0, 0]), Status::NoMemory);
    assert_eq!(h.w.mm.db.free_count() as u64, free);
    let held_n = held.len() as u64;
    for f in held {
        assert_eq!(h.w.mm.db.dec(f), Ok(true));
    }
    assert_eq!(
        h.w.mm.db.free_count() as u64,
        free + held_n,
        "every held frame back"
    );
    // a VMO of several steps' pages: committed and zeroed, charged to the job named, with the VMO rights less EXECUTE, plus DMA
    let pages = if cfg!(miri) { RANGE_STEP + 8 } else { 200 };
    let rich = h.child_job([NONE; 6]);
    let rj = h.job_of(rich);
    let before = h.w.jobs.usage(rj).unwrap().get(Resource::Pages);
    let v = h.ok(c, [res, pages, rich, 0, 0, 0]).0.unwrap();
    assert_eq!(
        h.w.jobs.usage(rj).unwrap().get(Resource::Pages),
        before + pages
    );
    let e = h.w.handles.get(Handle(v)).unwrap();
    assert_eq!(
        e.rights,
        Rights(
            (Rights::VMO.0 & !(VmoRights::EXECUTE.bits() | VmoRights::RESIZE.bits()))
                | VmoRights::DMA.bits()
        )
    );
    // (no COMMIT: DMA memory is fixed, committed at creation, and a commit of it is refused, OD213 (6), T307 B)
    assert!(!e.rights.contains(VmoRights::COMMIT.rights()));
    assert_eq!(
        h.err(nr::VMO_COMMIT, [v, 0, 4096, 0, 0, 0]),
        Status::AccessDenied
    );
    let f = h.frames(v, 0, pages);
    for &p in &f {
        assert!(
            (0..512).all(|i| h.w.mm.mem.read_u64((p << 12) + i * 8) == 0),
            "zeroed"
        );
    }
    h.close(v);
    assert_eq!(h.w.jobs.usage(rj).unwrap().get(Resource::Pages), before);
}

#[test]
fn the_io_limits_are_fields_of_the_limits_record_and_job_info_reads_them() {
    let mem = IoMem::default();
    let mut h = Host::new(&mem);
    let res = h.resource();
    let parent = h.child_job([NONE; 6]);
    assert_eq!(h.set_io_limits(0x999, 1, 1), Status::BadHandle);
    assert_eq!(h.set_io_limits(res, 1, 1), Status::WrongType);
    let weak = h.narrow(
        parent,
        Rights(Rights::JOB.0 & !JobRights::SET_LIMITS.bits()),
    );
    assert_eq!(h.set_io_limits(weak, 1, 1), Status::AccessDenied);
    // no default: unlimited until set
    assert_eq!(h.w.job_pair(parent, 12), (Some(0), Some(NONE)));
    assert_eq!(h.w.job_pair(parent, 13), (Some(0), Some(NONE)));
    assert_eq!(h.set_io_limits(parent, 8, 3), Status::Ok);
    assert_eq!(h.w.job_pair(parent, 12), (Some(0), Some(8)));
    assert_eq!(h.w.job_pair(parent, 13), (Some(0), Some(3)));
    // a child inherits the smaller cap and cannot exceed it
    let bytes: Vec<u8> = [NONE; 6].iter().flat_map(|v| v.to_le_bytes()).collect();
    h.w.poke(BASE, &bytes);
    let child = h.ok(nr::JOB_CREATE, [parent, BASE, 64, 0, 0, 0]).0.unwrap();
    assert_eq!(h.set_io_limits(child, 100, NONE), Status::Ok);
    assert_eq!(h.w.job_pair(child, 12), (Some(0), Some(8)));
    assert_eq!(h.w.job_pair(child, 13), (Some(0), Some(3)));
    let d = h
        .ok(nr::IODOMAIN_CREATE, [res, 20, child, 0, 0, 0])
        .0
        .unwrap();
    let v = h.dma(res, 9);
    assert_eq!(h.err(nr::IODOMAIN_MAP, [d, v, 0, 9, RW, 0]), Status::Quota);
    h.map(d, v, 0, 5, RW);
    assert_eq!(h.w.job_pair(child, 12), (Some(5), Some(8)));
    assert_eq!(
        h.w.job_pair(parent, 12),
        (Some(5), Some(8)),
        "counted on the ancestors"
    );
    // a new limit below the usage is not an error; later charges fail
    assert_eq!(h.set_io_limits(parent, 2, 3), Status::Ok);
    assert_eq!(h.err(nr::IODOMAIN_MAP, [d, v, 0, 1, RW, 0]), Status::Quota);
    assert_eq!(h.w.job_pair(child, 12), (Some(5), Some(2)));
    h.close(d);
    assert_eq!(h.w.job_pair(parent, 12), (Some(0), Some(2)));
}

/// 7.4: a device that faults the moment it is attached (a device a killed supervisor left running, 10.3), before the call has made
/// the domain's object: the record is kept, and DEVICE_FAULT is up when the handle is returned.
#[test]
fn a_fault_during_the_create_raises_device_fault_on_the_new_handle() {
    let mem = IoMem::default();
    let mut h = Host::new(&mem);
    let res = h.resource();
    h.fault_in_relax = Some((23, 0x5000));
    let d = h.domain(res, 23);
    assert!(
        h.fault_in_relax.is_none(),
        "the fault was taken during the create"
    );
    let sig = ipc::signals_of(&h.w.objs, &h.w.handles, Handle(d)).unwrap();
    assert_ne!(
        sig & signals::DEVICE_FAULT,
        0,
        "DEVICE_FAULT is up on the new handle"
    );
    let (_, a) = h.ok(nr::IODOMAIN_FAULT_READ, [d, 0, 0, 0, 0, 0]);
    assert_eq!(a, Some(0x5000));
}

#[test]
fn a_device_fault_reaches_the_supervisor() {
    let mem = IoMem::default();
    let mut h = Host::new(&mem);
    let res = h.resource();
    let d = h.domain(res, 21);
    let drv = h.narrow(d, Rights::IODOMAIN_DRIVER);
    let v = h.dma(res, 1);
    let iova = h.map(drv, v, 0, 1, io::READ);
    let sig = |h: &Host<'_>| ipc::signals_of(&h.w.objs, &h.w.handles, Handle(d)).unwrap();
    assert_eq!(sig(&h) & signals::DEVICE_FAULT, 0);
    // a write to a read mapping, and a read past it
    assert!(h.sim.write(21, iova, 7).is_err());
    assert!(h.sim.read(21, iova + 4096).is_err());
    h.fault_interrupt();
    assert_ne!(sig(&h) & signals::DEVICE_FAULT, 0);
    let (w1, a1) = h.ok(nr::IODOMAIN_FAULT_READ, [d, 0, 0, 0, 0, 0]);
    let w1 = w1.unwrap();
    assert_eq!(a1, Some(iova));
    assert_eq!((w1 >> io::DIRECTION_SHIFT) & 0xffff, io::DIR_WRITE);
    assert_eq!(w1 >> io::DROPPED_SHIFT, 0);
    assert_ne!(w1 & 0xffff, 0, "the cause");
    assert_ne!(sig(&h) & signals::DEVICE_FAULT, 0, "one more waits");
    let (w2, a2) = h.ok(nr::IODOMAIN_FAULT_READ, [d, 0, 0, 0, 0, 0]);
    assert_eq!(a2, Some(iova + 4096));
    assert_eq!((w2.unwrap() >> io::DIRECTION_SHIFT) & 0xffff, io::DIR_READ);
    assert_eq!(sig(&h) & signals::DEVICE_FAULT, 0, "the ring is empty");
    assert_eq!(
        h.err(nr::IODOMAIN_FAULT_READ, [d, 0, 0, 0, 0, 0]),
        Status::ShouldWait
    );
    // the driver cannot read them
    assert_eq!(
        h.err(nr::IODOMAIN_FAULT_READ, [drv, 0, 0, 0, 0, 0]),
        Status::AccessDenied
    );
}

#[test]
fn a_fence_that_never_completes_leaks_and_the_call_reports_it() {
    let mem = IoMem::default();
    let mut h = Host::new(&mem);
    let res = h.resource();
    let d = h.domain(res, 22);
    let v = h.dma(res, 2);
    let ok = h.map(d, v, 0, 1, RW);
    h.stall = true;
    // a map whose fence fails is unmapped again and is NO_MEMORY; the roll-back's fence cannot complete either, so its frames leak
    assert_eq!(
        h.err(nr::IODOMAIN_MAP, [d, v, 4096, 1, RW, 0]),
        Status::NoMemory
    );
    assert_eq!(h.timeouts, vec![Some(22), Some(22)]);
    // an unmap whose fence fails is still OK (4.4)
    h.ok(nr::IODOMAIN_UNMAP, [d, ok, 1, 0, 0, 0]);
    assert_eq!(h.timeouts.len(), 3);
    // (the store counts the fences it abandoned: the map's own fence is not one, its roll-back's is)
    assert_eq!(h.store.stats().fence_timeouts, 2);
    assert_eq!(h.store.stats().holds_leaked, 2);
    let id = h.vmo_id(v);
    h.close(v);
    assert!(
        h.w.vmos.pages(id).is_some(),
        "a leaked mapping's hold is never dropped"
    );
}

// ---- interrupt vectors (IOMMU7; IOMMU-SPEC 8.2 to 8.5, 6.2, 10.6) -------------------------------------------------------------------

const MSI_INVALID: u16 = 262;
const MSI_MISCONFIGURED: u16 = 263;

/// The route of vector handle `x` (the kernel's name for it).
fn vref(h: &Host<'_>, x: u64) -> ipc::VectorRef {
    ipc::interrupt_kind_of(&h.w.objs, &h.w.handles, Handle(x), Rights::WAIT)
        .unwrap()
        .1
        .expect("a vector")
}

/// Where vector handle `x` is placed: the hart of its open identity.
fn hart_of(h: &Host<'_>, x: u64) -> u16 {
    let (p, ready) = h.vecs.current(&h.ids, vref(h, x)).unwrap();
    assert!(ready, "the vector's identity is open");
    p.hart
}

/// Hart `f` goes offline as `hart_set_online` takes it: its routes evacuated, then the moves settled with no lock held.
fn evacuate(h: &mut Host<'_>, f: u16) -> bool {
    let usable: Vec<bool> = (0..HARTS)
        .map(|g| g != f && !h.harts.offline[usize::from(g)])
        .collect();
    let asked = &mut h.harts.asked;
    let vecs = &mut h.vecs;
    let r = h.ids.evacuate(
        f,
        |g| usable[usize::from(g)],
        |c| {
            vecs.note_evacuated(&c);
            match c {
                kcore::msiid::Evacuated::Cancelled { at, .. } => {
                    asked.insert(at.hart);
                }
                kcore::msiid::Evacuated::Moved { to, .. } => {
                    asked.insert(to.hart);
                }
                kcore::msiid::Evacuated::Replaced { from, to, .. } => {
                    asked.insert(from.hart);
                    asked.insert(to.hart);
                }
            }
        },
    );
    if r.is_err() {
        return false;
    }
    h.harts.offline[usize::from(f)] = true;
    h.relax_harts();
    true
}

/// Hart `f` goes offline as `offline` does, but its moves are left for the device worker's unit.
fn offline(h: &mut Host<'_>, f: u16) -> bool {
    if !evacuate(h, f) {
        return false;
    }
    kio::settle_moves(h);
    h.settle();
    true
}

fn vector_usage(h: &mut Host<'_>, job: u64) -> (Option<u64>, Option<u64>) {
    h.w.job_pair(job, 13)
}

/// The state every vector test ends in: no route, no identity, no file frame, no charge left behind (the leak oracle of 8.3).
fn at_baseline(h: &Host<'_>, free_ids: u64, frames: usize) {
    let c = h.vecs.counts();
    assert_eq!((c.live, c.dead, c.leaked), (0, 0, 0), "{c:?}");
    assert_eq!(h.ids.free_total(), free_ids, "every identity is free again");
    assert_eq!(
        h.w.mm.db.free_count(),
        frames,
        "every file frame is free again"
    );
    assert_eq!(
        h.no_route, 0,
        "no message reached an identity with no route"
    );
}

#[test]
fn iodomain_grant_vector_rows() {
    let mem = IoMem::default();
    let mut h = Host::new(&mem);
    let res = h.resource();
    let d = h.domain(res, 7);
    let drv = h.narrow(d, Rights::IODOMAIN_DRIVER);
    let v = h.dma(res, 1);
    let g = nr::IODOMAIN_GRANT_VECTOR;
    assert_eq!(h.err(g, [0x999, 0, 0, 0, 0, 0]), Status::BadHandle);
    assert_eq!(h.err(g, [v, 0, 0, 0, 0, 0]), Status::WrongType);
    assert_eq!(
        h.err(g, [drv, 0, 0, 0, 0, 0]),
        Status::AccessDenied,
        "a driver's handle cannot grant"
    );
    let all_but = h.narrow(
        d,
        Rights(Rights::IODOMAIN.0 & !DomainRights::IO_GRANT.bits()),
    );
    assert_eq!(h.err(g, [all_but, 0, 0, 0, 0, 0]), Status::AccessDenied);
    for bad in [2048, 1 << 16, 1 << 32, u64::MAX] {
        assert_eq!(h.err(g, [d, bad, 0, 0, 0, 0]), Status::InvalidArgs, "{bad}");
    }
    assert_eq!(
        h.err(g, [drv, 2048, 0, 0, 0, 0]),
        Status::AccessDenied,
        "ACCESS_DENIED before INVALID_ARGS"
    );
    // the pair to program: the window's page k, and the data word 1
    let (x, addr) = h.grant(d, 3);
    assert_eq!(addr, kcore::iodomain::IoDomains::vector_address(3));
    assert_eq!(addr % 4096, 0);
    assert_eq!(io::MSI_DATA, 1);
    let e = h.w.handles.get(Handle(x)).unwrap();
    assert_eq!(
        e.rights,
        Rights::INTERRUPT,
        "the rights of an interrupt object"
    );
    assert_eq!(
        h.err(g, [d, 3, 0, 0, 0, 0]),
        Status::BadState,
        "granted and live"
    );
    assert_eq!(
        h.err(g, [d, 2048, 0, 0, 0, 0]),
        Status::InvalidArgs,
        "INVALID_ARGS before BAD_STATE"
    );
    // (a device has MSI-X's 2048 vectors, IOL5: the last one, and one past the old 256)
    let (z, addr) = h.grant(d, 300);
    assert_eq!(addr, kcore::iodomain::IoDomains::vector_address(300));
    let (y, addr) = h.grant(d, 2047);
    assert_eq!(addr, kcore::iodomain::IoDomains::vector_address(2047));
    assert_ne!(x, y);
    assert_ne!(x, z);
    // a destroyed domain grants nothing
    h.ok(nr::IODOMAIN_DESTROY, [d, 0, 0, 0, 0, 0]);
    assert_eq!(h.err(g, [d, 4, 0, 0, 0, 0]), Status::BadState);
    assert_eq!(h.err(g, [d, 2048, 0, 0, 0, 0]), Status::InvalidArgs);
    // its vectors are dead: acknowledgement is BAD_STATE, and they never fire
    assert_eq!(
        h.err(nr::INTERRUPT_ACK, [x, 0, 0, 0, 0, 0]),
        Status::BadState
    );
    assert_eq!(
        h.err(nr::INTERRUPT_DELIVER_HERE, [y, 0, 0, 0, 0, 0]),
        Status::BadState
    );
    assert!(
        h.signal(7, 3).is_err(),
        "the quarantined device cannot interrupt"
    );
    assert!(!h.interrupt_pending(x));
    assert_eq!(h.vecs.counts().live, 0);
    assert!(h.timeouts.is_empty());
}

#[test]
fn a_granted_vector_fires_once_per_pending_bit_and_acknowledges() {
    let mem = IoMem::default();
    let mut h = Host::new(&mem);
    let free_ids = h.ids.free_total();
    let res = h.resource();
    let d = h.domain(res, 9);
    let frames = h.w.mm.db.free_count();
    let (x, _) = h.grant(d, 0);
    assert!(!h.interrupt_pending(x));
    assert!(h.signal(9, 0).is_ok());
    assert!(h.interrupt_pending(x), "the grant: its own vector fires");
    assert_eq!((h.notices, h.fired), (1, 1));
    // while fired, a message sets pending and sends nothing
    assert!(h.signal(9, 0).is_ok());
    assert_eq!(h.notices, 1, "masked: no notice");
    // the acknowledgement finds the bit and fires again at once
    let (claims, _) = h.ok(nr::INTERRUPT_ACK, [x, 0, 0, 0, 0, 0]);
    assert!(claims.is_some());
    assert!(
        h.interrupt_pending(x),
        "a message while masked fires again at once"
    );
    h.ok(nr::INTERRUPT_ACK, [x, 0, 0, 0, 0, 0]);
    assert!(!h.interrupt_pending(x), "armed again");
    assert_eq!(
        h.err(nr::INTERRUPT_ACK, [x, 0, 0, 0, 0, 0]),
        Status::BadState,
        "not fired"
    );
    assert!(h.signal(9, 0).is_ok());
    assert!(h.interrupt_pending(x));
    // the acknowledge right: a handle that can only wait cannot acknowledge or move it
    let waiter = h.narrow(x, Rights::WAIT);
    assert_eq!(
        h.err(nr::INTERRUPT_ACK, [waiter, 0, 0, 0, 0, 0]),
        Status::AccessDenied
    );
    assert_eq!(
        h.err(nr::INTERRUPT_DELIVER_HERE, [waiter, 0, 0, 0, 0, 0]),
        Status::AccessDenied
    );
    assert_eq!(
        h.err(nr::INTERRUPT_DELIVER_HERE, [0x999, 0, 0, 0, 0, 0]),
        Status::BadHandle
    );
    assert_eq!(
        h.err(nr::INTERRUPT_DELIVER_HERE, [d, 0, 0, 0, 0, 0]),
        Status::WrongType
    );
    h.close(waiter);
    h.close(x);
    at_baseline(&h, free_ids, frames);
    assert!(h.signal(9, 0).is_err(), "revoked: the entry is invalid");
    h.close(d);
}

#[test]
fn an_ungranted_or_forged_message_faults_and_is_delivered_to_nobody() {
    let mem = IoMem::default();
    let mut h = Host::new(&mem);
    let res = h.resource();
    let d = h.domain(res, 11);
    let (x, addr) = h.grant(d, 2);
    let base = (h.notices, h.fired);
    // a page of the window whose vector is not granted: the entry is invalid
    assert_eq!(h.signal(11, 5), Err(MSI_INVALID));
    let (w, a) = h.ok(nr::IODOMAIN_FAULT_READ, [d, 0, 0, 0, 0, 0]);
    assert_eq!(w.unwrap() & 0xffff, u64::from(MSI_INVALID));
    let _ = a; // (QEMU reports an MSI fault with no address: iotval 0)
               // a data word no file holds, and a misaligned address: misconfigured
    assert_eq!(h.signal_raw(11, addr, 4096), Err(MSI_MISCONFIGURED));
    assert_eq!(h.signal_raw(11, addr + 2, 1), Err(MSI_MISCONFIGURED));
    // a real interrupt file's page, from the device: an ordinary translation fault, nothing written
    assert!(h.signal_raw(11, IMSIC_BASE, 1).is_err());
    // another device's message to this domain's window reaches nothing
    assert!(h.signal(12, 2).is_err());
    assert_eq!((h.notices, h.fired), base, "nothing was delivered");
    assert!(!h.interrupt_pending(x));
    // a data word other than 1 on a granted page: a stray bit in its own file, found and counted at the acknowledgement
    assert!(h.signal_raw(11, addr, 5).is_ok());
    assert_eq!((h.notices, h.fired), base, "a stray bit sends nothing");
    assert!(h.signal(11, 2).is_ok());
    assert!(h.interrupt_pending(x));
    let strays = |h: &Host<'_>| h.vecs.counts().strays + h.store.stats().strays;
    assert_eq!(strays(&h), 0);
    h.ok(nr::INTERRUPT_ACK, [x, 0, 0, 0, 0, 0]);
    assert_eq!(strays(&h), 1, "the stray bit is cleared and counted");
    // and at revoke
    assert!(h.signal_raw(11, addr, 9).is_ok());
    h.close(x);
    assert_eq!(strays(&h), 2);
    assert_eq!(h.no_route, 0);
    h.close(d);
}

#[test]
fn revoke_stops_the_vector_and_gives_everything_back() {
    let mem = IoMem::default();
    let mut h = Host::new(&mem);
    let free_ids = h.ids.free_total();
    let res = h.resource();
    let job = h.child_job([NONE; 6]);
    let j = h.job_of(job);
    let frames = h.w.mm.db.free_count();
    let d = h
        .ok(nr::IODOMAIN_CREATE, [res, 13, job, 0, 0, 0])
        .0
        .unwrap();
    let bytes = h.kernel_bytes(j);
    let (x, _) = h.grant(d, 1);
    let (y, _) = h.grant(d, 2);
    assert_eq!(vector_usage(&mut h, job).0, Some(2));
    assert!(h.kernel_bytes(j) > bytes, "a file each, charged");
    assert_eq!(h.ids.free_total(), free_ids - 2);
    assert!(h.signal(13, 1).is_ok());
    assert!(h.interrupt_pending(x));
    // a duplicate keeps it live; the last handle revokes it
    let x2 = h.narrow(x, Rights::WAIT);
    h.close(x);
    assert!(h.signal(13, 1).is_ok(), "one handle is left");
    h.close(x2);
    assert_eq!(
        h.signal(13, 1),
        Err(MSI_INVALID),
        "revoked: invalid, the cached entry dropped"
    );
    assert_eq!(vector_usage(&mut h, job).0, Some(1));
    assert_eq!(h.ids.free_total(), free_ids - 1);
    // the index can be granted again
    let (x3, _) = h.grant(d, 1);
    assert!(h.signal(13, 1).is_ok());
    assert!(h.interrupt_pending(x3));
    // the domain's destruction revokes the rest; the handles stay, dead. The call returns with the records released; the identities are retired
    // and the charges given back by the device worker (ODV1), whose unit the host runs, and TERMINATED rises when all of it is done
    h.dispatch(nr::IODOMAIN_DESTROY, [d, 0, 0, 0, 0, 0])
        .expect("handled")
        .expect("destroyed");
    h.settle_domains();
    assert_eq!(
        h.ids.free_total(),
        free_ids,
        "every identity retired once the worker ran"
    );
    assert_eq!(
        h.terminated_raised, 1,
        "TERMINATED raised once, on the domain"
    );
    assert_eq!(
        h.vecs.counts().dead,
        0,
        "no route left to credit after the destroy"
    );
    assert_eq!(vector_usage(&mut h, job).0, Some(0));
    assert_eq!(
        h.kernel_bytes(j),
        3 * kcore::ipc::OBJECT_BYTES,
        "the domain's bytes and its files' given back: what is left is the objects of the domain and of the two interrupts whose handles are still open (`y`, `x3`), charged to the job the domain's call named (AC4)"
    );
    assert_eq!(
        h.err(nr::INTERRUPT_ACK, [x3, 0, 0, 0, 0, 0]),
        Status::BadState
    );
    assert_eq!(
        h.err(nr::INTERRUPT_ACK, [y, 0, 0, 0, 0, 0]),
        Status::BadState
    );
    h.close(x3);
    h.close(y);
    h.close(d);
    at_baseline(&h, free_ids, frames);
    assert!(h.timeouts.is_empty());
}

#[test]
fn the_vector_limit_is_hierarchical_and_a_refusal_charges_nothing() {
    let mem = IoMem::default();
    let mut h = Host::new(&mem);
    let free_ids = h.ids.free_total();
    let res = h.resource();
    let parent = h.child_job([NONE; 6]);
    assert_eq!(h.set_io_limits(parent, NONE, 2), Status::Ok);
    let bytes: Vec<u8> = [NONE; 6].iter().flat_map(|v| v.to_le_bytes()).collect();
    h.w.poke(BASE, &bytes);
    let child = h.ok(nr::JOB_CREATE, [parent, BASE, 64, 0, 0, 0]).0.unwrap();
    let a = h
        .ok(nr::IODOMAIN_CREATE, [res, 14, child, 0, 0, 0])
        .0
        .unwrap();
    let b = h
        .ok(nr::IODOMAIN_CREATE, [res, 15, parent, 0, 0, 0])
        .0
        .unwrap();
    let (x, _) = h.grant(a, 0);
    let (_y, _) = h.grant(b, 0);
    assert_eq!(
        vector_usage(&mut h, parent),
        (Some(2), Some(2)),
        "the child's vector counts on the parent"
    );
    let used = h.ids.free_total();
    assert_eq!(
        h.err(nr::IODOMAIN_GRANT_VECTOR, [a, 1, 0, 0, 0, 0]),
        Status::Quota
    );
    assert_eq!(vector_usage(&mut h, child).0, Some(1), "nothing charged");
    assert_eq!(h.ids.free_total(), used, "no identity taken");
    // the charge comes back when the vector's identity is free again, before the close returns
    h.close(x);
    assert_eq!(vector_usage(&mut h, parent).0, Some(1));
    let (x, _) = h.grant(a, 1);
    assert_eq!(vector_usage(&mut h, child).0, Some(1));
    h.close(x);
    h.close(_y);
    h.close(a);
    h.close(b);
    assert_eq!(vector_usage(&mut h, parent).0, Some(0));
    assert_eq!(h.ids.free_total(), free_ids);
}

/// ODV2 (owner answer 4): the placement a first wait asks for is the device worker's; one that finds the waiter's file full fails, leaves the vector where it was and
/// counts (`placements().1`), and the next first wait or acknowledgement from that hart asks again and succeeds once an identity is free.
#[test]
fn placement_retries_after_a_full_file() {
    use kcore::msiid::Route;
    let mem = IoMem::default();
    let mut h = Host::new(&mem);
    let res = h.resource();
    let d = h.domain(res, 17);
    h.harts.here = 2;
    let (x, _) = h.grant(d, 0);
    let first = hart_of(&h, x);
    let target: u16 = if first == 3 { 1 } else { 3 };
    // the target's file is filled to its last identity (routes of sources no object owns)
    let mut held = Vec::new();
    let mut s = 1000u32;
    while let Some(id) = h.ids.alloc(target, Route::Wired(s)) {
        held.push(kcore::msiid::Place { hart: target, id });
        s += 1;
    }
    assert_eq!(h.ids.free_on(target), 0);
    let (_, rw) = (0, h.vecs.words());
    let (placed0, failed0) = rw.placements();
    h.harts.here = target;
    kio::first_wait_vector(&mut h, Handle(x));
    h.settle();
    assert_eq!(
        hart_of(&h, x),
        first,
        "no room on the waiter's file: it stays where it was"
    );
    let (placed1, failed1) = rw.placements();
    assert_eq!(
        (placed1, failed1),
        (placed0, failed0 + 1),
        "the failed placement is counted"
    );
    assert_eq!(
        rw.unplaced(),
        1,
        "the route is unplaced again, so that the next ask is made"
    );
    // one identity comes free on the waiter's file; the vector fires and is acknowledged from there
    let p = held.pop().expect("an identity held");
    h.ids.end(p).expect("end");
    h.harts.asked.insert(target);
    h.relax_harts();
    assert!(h.ids.free_on(target) > 0, "an identity is free");
    assert!(h.signal(17, 0).is_ok());
    assert!(h.interrupt_pending(x));
    h.ok(nr::INTERRUPT_ACK, [x, 0, 0, 0, 0, 0]);
    h.settle();
    assert_eq!(
        hart_of(&h, x),
        target,
        "the acknowledgement asked again and the worker placed it"
    );
    assert_eq!(rw.placements().0, placed0 + 1);
    assert_eq!(rw.unplaced(), 0);
    for p in held {
        let _ = h.ids.end(p);
    }
    h.relax_harts();
    h.close(x);
}

/// ODV2 review: `interrupt_deliver_here` is the later word. A first wait's request that the worker has not made yet is cancelled by it, and the vector stays where
/// the explicit call put it (the worker would otherwise move it on to the first waiter's hart for good, placement being once).
#[test]
fn deliver_here_cancels_an_earlier_placement_request() {
    let mem = IoMem::default();
    let mut h = Host::new(&mem);
    let res = h.resource();
    let d = h.domain(res, 17);
    h.harts.here = 2;
    let (x, _) = h.grant(d, 0);
    let first = hart_of(&h, x);
    let waiter: u16 = (0..4u16).find(|&f| f != first && f != 2).expect("a hart");
    h.harts.here = waiter;
    kio::first_wait_vector(&mut h, Handle(x));
    // (the request is made, the worker has not run) the explicit call from hart 2
    h.harts.here = 2;
    h.ok(nr::INTERRUPT_DELIVER_HERE, [x, 0, 0, 0, 0, 0]);
    h.settle();
    assert_eq!(hart_of(&h, x), 2, "the explicit call's placement stands");
    assert_eq!(h.vecs.words().unplaced(), 0);
    h.close(x);
}

/// A route another thread is moving is slept for, not spun for: that thread may be preempted on the caller's hart at a lower priority
/// (the device worker), and a spin never lets it run (`interrupt_deliver_here` answered BAD_STATE, smoke 49439926603).
#[test]
fn deliver_here_sleeps_for_a_move_that_needs_its_hart() {
    let mem = IoMem::default();
    let mut h = Host::new(&mem);
    let res = h.resource();
    let d = h.domain(res, 17);
    h.harts.here = 2;
    let (x, _) = h.grant(d, 0);
    let to: u16 = (0..4u16)
        .find(|&f| f != hart_of(&h, x) && f != 2)
        .expect("a hart");
    let v = vref(&h, x);
    // a move to `to` has begun: the route is busy until its mover runs again
    assert!(matches!(
        h.vecs.move_to(&mut h.ids, &mut h.harts, v, to),
        Ok(kcore::iovec::Moved::Retarget)
    ));
    h.preempted_mover = Some(v);
    let (before, completions) = (h.move_ends, h.completions);
    h.ok(nr::INTERRUPT_DELIVER_HERE, [x, 0, 0, 0, 0, 0]);
    assert!(
        h.preempted_mover.is_none(),
        "the call slept and the mover ran"
    );
    assert!(
        h.move_ends >= before + 2,
        "the mover's move and the call's own each said they ended"
    );
    assert_eq!(
        h.completions, completions,
        "a move is no destruction's progress"
    );
    h.settle();
    assert_eq!(hart_of(&h, x), 2);
    h.close(x);
}

/// ODV2 review: the cancel that lands after the worker's pre-check and before its move (the check inside the move's own section is what honours it).
#[test]
fn a_cancel_between_the_workers_check_and_its_move_is_honoured() {
    let mem = IoMem::default();
    let mut h = Host::new(&mem);
    let res = h.resource();
    let d = h.domain(res, 17);
    h.harts.here = 2;
    let (x, _) = h.grant(d, 0);
    let first = hart_of(&h, x);
    let waiter: u16 = (0..4u16).find(|&f| f != first && f != 2).expect("a hart");
    h.harts.here = waiter;
    let v = vref(&h, x);
    h.cancel_taken = Some((v, 1));
    kio::first_wait_vector(&mut h, Handle(x));
    h.settle();
    assert!(
        h.cancel_taken.is_none(),
        "the cancel was made in the window"
    );
    assert_eq!(
        hart_of(&h, x),
        first,
        "the worker's move did not follow the cancel"
    );
    assert_eq!(h.vecs.words().placements().0, 0, "no placement was counted");
    h.close(x);
}

/// ODV2 review: an `interrupt_deliver_here` that fails (NO_MEMORY) changes nothing: the placement it cancelled is asked again.
#[test]
fn a_failed_deliver_here_leaves_the_vector_unplaced() {
    let mem = IoMem::default();
    let mut h = Host::new(&mem);
    let res = h.resource();
    let d = h.domain(res, 17);
    h.harts.here = 2;
    let (x, _) = h.grant(d, 0);
    assert_eq!(h.vecs.words().unplaced(), 1);
    // hart 3 has no free identity left
    let mut s = 1000;
    while h.ids.alloc(3, kcore::msiid::Route::Wired(s)).is_some() {
        s += 1;
    }
    h.harts.here = 3;
    let st = h.err(nr::INTERRUPT_DELIVER_HERE, [x, 0, 0, 0, 0, 0]);
    assert_eq!(st, abi::status::Status::NoMemory);
    assert_eq!(
        h.vecs.words().unplaced(),
        1,
        "still waiting for its placement"
    );
    h.close(x);
}

#[test]
fn placement_moves_and_hart_offline_keep_every_message() {
    let mem = IoMem::default();
    let mut h = Host::new(&mem);
    let free_ids = h.ids.free_total();
    let res = h.resource();
    let frames = h.w.mm.db.free_count();
    let d = h.domain(res, 17);
    h.harts.here = 2;
    let (x, _) = h.grant(d, 0);
    // placed at the grant on the hart with the fewest routes (hart 0 has none taken here: identity counts decide)
    let first = hart_of(&h, x);
    // the first wait moves it to the hart that waits, once
    h.harts.here = 3;
    kio::first_wait_vector(&mut h, Handle(x));
    h.settle();
    assert_eq!(hart_of(&h, x), 3, "the first wait places it");
    h.harts.here = 1;
    kio::first_wait_vector(&mut h, Handle(x));
    h.settle();
    assert_eq!(hart_of(&h, x), 3, "only the first");
    assert!(h.signal(17, 0).is_ok());
    assert!(h.interrupt_pending(x));
    h.ok(nr::INTERRUPT_ACK, [x, 0, 0, 0, 0, 0]);
    assert_eq!(
        hart_of(&h, x),
        3,
        "an acknowledgement after placement issues no move"
    );
    // the explicit move
    h.harts.here = 1;
    h.ok(nr::INTERRUPT_DELIVER_HERE, [x, 0, 0, 0, 0, 0]);
    assert_eq!(hart_of(&h, x), 1);
    assert_eq!(
        h.ids.free_total(),
        free_ids - 1,
        "the old identity was retired"
    );
    assert!(h.signal(17, 0).is_ok());
    assert!(h.interrupt_pending(x), "delivered on the new identity");
    h.ok(nr::INTERRUPT_ACK, [x, 0, 0, 0, 0, 0]);
    // its hart goes offline: it moves to another, and a message right after still arrives
    assert!(offline(&mut h, 1));
    let now = hart_of(&h, x);
    assert_ne!(now, 1);
    assert_eq!(h.ids.free_total(), free_ids - 1);
    assert!(h.signal(17, 0).is_ok());
    assert!(h.interrupt_pending(x));
    h.ok(nr::INTERRUPT_ACK, [x, 0, 0, 0, 0, 0]);
    let _ = first;
    h.close(x);
    h.close(d);
    at_baseline(&h, free_ids, frames);
}

/// 8.3 and 6.4 (review of IOMMU7): a grant whose chosen hart does not answer takes an identity on the calling hart instead and
/// succeeds (NO_MEMORY is only for the causes 8.3 lists); the unanswered identity is retired when its hart answers.
#[test]
fn a_grant_whose_hart_does_not_answer_is_placed_on_the_calling_hart() {
    let mem = IoMem::default();
    let mut h = Host::new(&mem);
    let free_ids = h.ids.free_total();
    let frames = h.w.mm.db.free_count();
    let res = h.resource();
    let d = h.domain(res, 24);
    // (hart 0 has the fewest routes and is chosen first; the caller runs on hart 3)
    h.harts.here = 3;
    h.harts.deaf = Some(0);
    let (x, _) = h.grant(d, 0);
    assert_eq!(hart_of(&h, x), 3, "placed on the calling hart");
    assert!(h.signal(24, 0).is_ok());
    assert!(h.interrupt_pending(x), "and delivered");
    h.harts.deaf = None;
    h.close(x);
    h.close(d);
    at_baseline(&h, free_ids, frames);
}

/// 8.5, hart offline (review of IOMMU7): the hart a move is going to goes offline before the move's fence. The evacuation's settle
/// skips the busy route; the fence then names an identity the route has already left, which asks for a settle, and the settle moves
/// the entry to the identity the evacuation opened. The vector ends on an online hart and is delivered.
#[test]
fn a_hart_going_offline_during_a_move_is_settled_when_the_move_fences() {
    let mem = IoMem::default();
    let mut h = Host::new(&mem);
    let free_ids = h.ids.free_total();
    let frames = h.w.mm.db.free_count();
    let res = h.resource();
    let d = h.domain(res, 26);
    let (x, _) = h.grant(d, 0);
    let v = vref(&h, x);
    let from = hart_of(&h, x);
    let to = (from + 1) % HARTS;
    // the move begins on hart `to`: its identity, the entry rewritten, the fence queued (not yet run)
    h.harts.here = to;
    assert_eq!(
        h.vecs.move_here(&mut h.ids, &mut h.harts, v),
        Ok(kcore::iovec::Moved::Retarget)
    );
    let (ids, harts, vecs, mem) = (&h.ids, &h.harts, &mut h.vecs, h.io);
    let t = h
        .store
        .with_io(&mut h.sim, |s| vecs.retarget_begin(ids, harts, s, mem, v));
    let Ok(Some(ticket)) = t else {
        panic!("the move's fence queued: {t:?}")
    };
    // hart `to` goes offline before the fence
    h.harts.here = from;
    assert!(offline(&mut h, to));
    // the fence completes, naming the identity on `to` that the route has left
    h.sim.process_commands();
    let _ = h.store.poll(&mut h.sim, ticket);
    let (ids, harts, vecs) = (&mut h.ids, &mut h.harts, &mut h.vecs);
    assert_eq!(
        h.store
            .with_io(&mut h.sim, |s| vecs.fenced(ids, harts, s, v)),
        Ok(true)
    );
    let (now, _) = h.vecs.current(&h.ids, v).unwrap();
    assert_ne!(
        Some(now),
        h.vecs.named(v),
        "the entry names the identity left"
    );
    assert!(h.vecs.take_resettle(), "the fence asks for a settle");
    kio::settle_moves(&mut h);
    h.settle();
    let (now, ready) = h.vecs.current(&h.ids, v).unwrap();
    assert!(ready);
    assert_eq!(
        Some(now),
        h.vecs.named(v),
        "settled: the entry names the open identity"
    );
    assert_ne!(now.hart, to, "on an online hart");
    assert!(h.signal(26, 0).is_ok());
    assert!(h.interrupt_pending(x), "delivered");
    h.close(x);
    h.close(d);
    at_baseline(&h, free_ids, frames);
}

/// IO8 and 8.4 (review of IOMMU7): a move whose fence does not complete leaks the vector with its file disabled, so a device that
/// goes on sending to it sends no notice (no flood); `interrupt_deliver_here` says the move did not happen (BAD_STATE).
#[test]
fn a_vector_leaked_by_a_fence_timeout_is_disabled() {
    let mem = IoMem::default();
    let mut h = Host::new(&mem);
    let res = h.resource();
    let d = h.domain(res, 25);
    let (x, _) = h.grant(d, 0);
    let from = hart_of(&h, x);
    h.harts.here = (from + 1) % HARTS;
    h.stall = true;
    let tables = h.store.stats().tables_leaked;
    assert_eq!(
        h.err(nr::INTERRUPT_DELIVER_HERE, [x, 0, 0, 0, 0, 0]),
        Status::BadState,
        "the move's fence did not complete"
    );
    assert_eq!(h.vecs.counts().leaked, 1);
    assert_eq!(
        h.store.stats().tables_leaked,
        tables + 1,
        "the frame that holds its file is counted as leaked"
    );
    let notices = h.notices;
    for _ in 0..4 {
        let _ = h.signal(25, 0);
    }
    assert_eq!(h.notices, notices, "a leaked vector's file sends no notice");
    assert!(!h.interrupt_pending(x));
    assert_eq!(
        h.err(nr::INTERRUPT_ACK, [x, 0, 0, 0, 0, 0]),
        Status::BadState,
        "and cannot be armed again"
    );
}

// ---- AC4: the device-domain calls name the job they charge, and a job's policy may deny a kind --------------------------------------------------------

/// A child job of the root made with a limits record whose creation-policy word is `deny` (`job_create`'s whole record, 13 words), as a MANAGE handle.
fn policy_job(h: &mut Host<'_>, deny: u64) -> u64 {
    let root = h.root_job(Rights::JOB);
    let mut words = vec![NONE; 8];
    words.extend([0, 0, 0, 0, deny]);
    let bytes: Vec<u8> = words.iter().flat_map(|v| v.to_le_bytes()).collect();
    h.w.poke(BASE, &bytes);
    h.ok(nr::JOB_CREATE, [root, BASE, 104, 0, 0, 0]).0.unwrap()
}

fn objects(h: &Host<'_>, job: JobId) -> u64 {
    h.w.jobs.usage(job).unwrap().get(Resource::Objects)
}

#[test]
fn the_device_domain_calls_charge_the_named_job_and_honour_its_policy() {
    let mem = IoMem::default();
    let mut h = Host::new(&mem);
    let res = h.resource();
    // the caller is in a job of its own, so that what it is not charged can be told from what the named job is
    let me =
        h.w.jobs
            .create(JobId::ROOT, kcore::job::Limits::UNLIMITED)
            .unwrap();
    h.w.job = me;
    let (free, denies) = (
        policy_job(&mut h, 0),
        policy_job(
            &mut h,
            abi::deny::DEVICE_DOMAIN | abi::deny::VMO | abi::deny::INTERRUPT,
        ),
    );
    let (jf, jd) = (h.job_of(free), h.job_of(denies));
    // the VMO and the domain are charged to the job the call names, object and memory alike, and not to the caller's job
    let (mine, theirs) = (objects(&h, me), objects(&h, jf));
    let v = h
        .ok(nr::VMO_CREATE_DMA_IN, [res, 1, free, 0, 0, 0])
        .0
        .unwrap();
    assert_eq!(
        objects(&h, jf),
        theirs + 1,
        "the DMA VMO's object is the named job's"
    );
    assert_eq!(objects(&h, me), mine, "and not the caller's");
    assert_eq!(h.w.jobs.usage(jf).unwrap().get(Resource::Pages), 1);
    let d = h
        .ok(nr::IODOMAIN_CREATE, [res, 1, free, 0, 0, 0])
        .0
        .unwrap();
    assert_eq!(
        objects(&h, jf),
        theirs + 2,
        "the domain's object is the named job's"
    );
    assert_eq!(objects(&h, me), mine);
    let _ = (v, d);
    // job 0 is the caller's own
    let v0 = h.ok(nr::VMO_CREATE_DMA_IN, [res, 1, 0, 0, 0, 0]).0.unwrap();
    assert_eq!(
        objects(&h, me),
        mine + 1,
        "job 0 charges the caller's own job"
    );
    let _ = v0;
    // a denied kind: ACCESS_DENIED with nothing charged or made
    let snapshot = |h: &Host<'_>| {
        (
            h.w.jobs.usage(JobId::ROOT).unwrap(),
            h.w.jobs.usage(jd).unwrap(),
            h.w.objs.live(),
            h.w.jobs.kernel_frames(),
        )
    };
    let before = snapshot(&h);
    assert_eq!(
        h.err(nr::VMO_CREATE_DMA_IN, [res, 1, denies, 0, 0, 0]),
        Status::AccessDenied
    );
    assert_eq!(
        h.err(nr::IODOMAIN_CREATE, [res, 2, denies, 0, 0, 0]),
        Status::AccessDenied
    );
    assert_eq!(
        snapshot(&h),
        before,
        "a denied create charged and made nothing"
    );
    // and the device is free: the refused create did not claim it
    h.domain(res, 2);
    // a domain whose job forbids interrupts cannot grant a vector: the interrupt would be charged there
    let d2 = h
        .ok(nr::IODOMAIN_CREATE, [res, 3, free, 0, 0, 0])
        .0
        .unwrap();
    let only = policy_job(&mut h, abi::deny::INTERRUPT);
    let d3 = h
        .ok(nr::IODOMAIN_CREATE, [res, 4, only, 0, 0, 0])
        .0
        .unwrap();
    let jo = h.job_of(only);
    let before = (h.w.jobs.usage(jo).unwrap(), h.w.objs.live());
    assert_eq!(
        h.err(nr::IODOMAIN_GRANT_VECTOR, [d3, 0, 0, 0, 0, 0]),
        Status::AccessDenied
    );
    assert_eq!((h.w.jobs.usage(jo).unwrap(), h.w.objs.live()), before);
    let jfree = h.job_of(free);
    let (mine, theirs) = (objects(&h, me), objects(&h, jfree));
    let (x, _) = h.grant(d2, 0);
    assert!(x != 0, "the other domain's job allows it");
    assert_eq!(
        objects(&h, jfree),
        theirs + 1,
        "the interrupt object is charged to the domain's job"
    );
    assert_eq!(objects(&h, me), mine, "and not to the caller's");
}

// ---- ODV1 review: the device worker's cases the kernel's tests reach only by luck -----------------------------------------------------

/// A create refused for a destruction that has begun and not ended waits for the worker (the lift's wait) and then succeeds: the refusal is not final, and the
/// create is not answered BAD_STATE for the worker's lateness.
#[test]
fn a_create_that_meets_a_begun_destruction_waits_for_the_worker() {
    let mem = IoMem::default();
    let mut h = Host::new(&mem);
    let res = h.resource();
    let d = h.domain(res, 31);
    h.worker_held = true;
    h.close(d);
    assert!(
        h.store.unfinished(),
        "the destruction is begun, the worker has not run"
    );
    assert_eq!(h.completion_waits, 0);
    let again = h.domain(res, 31);
    assert!(
        h.completion_waits >= 1,
        "the create waited for a completion"
    );
    assert!(!h.worker_held);
    h.close(again);
    h.settle_domains();
    assert!(!h.store.unfinished());
}

/// The create that meets a destruction the worker ends on the store's side between the create's refusal and its look (the slot gone, the release over, the
/// completion not yet noted) is not final-refused: whichever look of the create the worker's run falls before, a domain is made (the second hand-started smoke's
/// `device_teardown_is_off_other_calls`: BAD_STATE for a destroy this caller had just made).
#[test]
fn a_create_does_not_refuse_for_a_destruction_that_ends_between_its_refusal_and_its_look() {
    for at in 1..=8u32 {
        let mem = IoMem::default();
        let mut h = Host::new(&mem);
        let res = h.resource();
        let d = h.domain(res, 33);
        h.worker_held = true;
        h.close(d);
        h.worker_held = false;
        h.pending_unit = false;
        assert!(h.store.unfinished(), "begun, and the worker has not run");
        h.run_worker_before_iommu = Some(at);
        let r = h.call(nr::IODOMAIN_CREATE, [res, 33, 0, 0, 0, 0]);
        h.run_worker_before_iommu = None;
        h.release_notes();
        assert!(
            r.is_ok(),
            "the worker ran before look {at} of the create: {:?}",
            r.err().map(|e| e.0)
        );
        h.close(r.unwrap().0.unwrap());
        h.settle_domains();
        assert!(!h.store.unfinished());
    }
}

/// The kernel bytes a job holds with one domain, and with one granted vector more.
fn bytes_of_a_domain_and_a_vector() -> (u64, u64) {
    let mem = IoMem::default();
    let mut h = Host::new(&mem);
    let res = h.resource();
    let job = h.child_job([NONE; 6]);
    let j = h.job_of(job);
    let d = h
        .ok(nr::IODOMAIN_CREATE, [res, 41, job, 0, 0, 0])
        .0
        .unwrap();
    let alone = h.kernel_bytes(j);
    let _ = h.grant(d, 0);
    (alone, h.kernel_bytes(j))
}

/// A job whose kernel bytes hold one domain and one granted vector and no more (the pages limit's eighth, in bytes).
fn tight_job(h: &mut Host<'_>) -> u64 {
    let pages = bytes_of_a_domain_and_a_vector().1.div_ceil(512);
    h.child_job([NONE, NONE, pages, NONE, NONE, NONE])
}

/// ODV1: a create refused QUOTA for what the job's last domain and its vector still hold, while their destruction is in progress, waits for the worker and
/// then succeeds: the credit is the worker's, and a create right after a destroy by the same caller is not refused for its lateness.
#[test]
fn a_create_refused_for_quota_while_a_destruction_gives_back_waits_for_the_worker() {
    let mem = IoMem::default();
    let mut h = Host::new(&mem);
    let res = h.resource();
    let job = tight_job(&mut h);
    let d = h
        .ok(nr::IODOMAIN_CREATE, [res, 41, job, 0, 0, 0])
        .0
        .unwrap();
    let (v, _) = h.grant(d, 0);
    assert_eq!(
        h.err(nr::IODOMAIN_CREATE, [res, 42, job, 0, 0, 0]),
        Status::Quota,
        "the job holds one domain's worth"
    );
    h.worker_held = true;
    h.close(v);
    h.close(d);
    h.worker_held = false;
    h.pending_unit = false;
    let again = h
        .ok(nr::IODOMAIN_CREATE, [res, 42, job, 0, 0, 0])
        .0
        .unwrap();
    h.close(again);
    h.settle_domains();
}

/// The credit of a vector's charge comes after its route's identities are retired by their harts: a create refused QUOTA for it, with the store's destruction
/// over, waits for it (bounded) and then succeeds when the hart answers.
#[test]
fn a_create_refused_for_quota_while_a_vector_charge_is_not_yet_credited_waits_for_it() {
    let mem = IoMem::default();
    let mut h = Host::new(&mem);
    let res = h.resource();
    let job = tight_job(&mut h);
    let d = h
        .ok(nr::IODOMAIN_CREATE, [res, 41, job, 0, 0, 0])
        .0
        .unwrap();
    h.harts.here = 3;
    let (v, _) = h.grant(d, 0);
    h.harts.deaf = Some(0);
    h.close(v);
    h.close(d);
    assert!(!h.store.unfinished(), "the store's side is over");
    assert!(
        h.vecs.settling() > 0,
        "the vector's identity waits for its hart"
    );
    // (the job's limit leaves room for a domain only once the vector's charge, not yet credited, is given back: another thread took the rest: the limit is lowered here)
    assert!(
        h.kernel_bytes(h.job_of(job)) > 0,
        "the vector's charge is still held"
    );
    assert_eq!(
        h.set_page_limit(job, bytes_of_a_domain_and_a_vector().0.div_ceil(512)),
        Status::Ok
    );
    assert_eq!(
        h.err(nr::IODOMAIN_CREATE, [res, 42, job, 0, 0, 0]),
        Status::Quota,
        "no room until the credit"
    );
    h.look_hook = Some(|h| h.harts.deaf = None);
    let r = h.call(nr::IODOMAIN_CREATE, [res, 42, job, 0, 0, 0]);
    let again = r.unwrap().0.unwrap();
    h.look_hook = None;
    h.close(again);
    h.settle_domains();
}

/// A hart that never answers does not hold a create for ever: the refusal stands after the bounded wait.
#[test]
fn a_create_refused_for_quota_does_not_wait_for_ever_on_a_hart_that_does_not_answer() {
    let mem = IoMem::default();
    let mut h = Host::new(&mem);
    let res = h.resource();
    let job = tight_job(&mut h);
    let d = h
        .ok(nr::IODOMAIN_CREATE, [res, 41, job, 0, 0, 0])
        .0
        .unwrap();
    h.harts.here = 3;
    let (v, _) = h.grant(d, 0);
    h.harts.deaf = Some(0);
    h.close(v);
    h.close(d);
    assert_eq!(
        h.set_page_limit(job, bytes_of_a_domain_and_a_vector().0.div_ceil(512)),
        Status::Ok
    );
    assert_eq!(
        h.err(nr::IODOMAIN_CREATE, [res, 42, job, 0, 0, 0]),
        Status::Quota
    );
    h.harts.deaf = None;
    h.settle_domains();
}

/// A BAD_STATE for a device that has a live domain is final at once, whatever other devices' destructions end meanwhile (no starvation by unrelated work).
#[test]
fn a_create_for_a_device_with_a_live_domain_is_refused_at_once_whatever_ends_elsewhere() {
    let mem = IoMem::default();
    let mut h = Host::new(&mem);
    let res = h.resource();
    let _live = h.domain(res, 43);
    // (each look is followed by an unrelated destruction ending: a domain of a device of its own made and closed, 16 times)
    h.look_hook = Some(|h| {
        if h.hook_runs < 16 {
            let res = h.resource();
            let d = h.domain(res, 44 + h.hook_runs);
            h.hook_runs += 1;
            h.close(d);
        }
    });
    let before = h.looks;
    let r = h
        .dispatch(nr::IODOMAIN_CREATE, [res, 43, 0, 0, 0, 0])
        .unwrap();
    assert_eq!(r.err().map(|e| e.0), Some(Status::BadState));
    h.look_hook = None;
    assert!(
        h.looks - before < 8,
        "{} looks for one refusal",
        h.looks - before
    );
}

/// The create's own failure, its object refused after its domain was made (the job's object limit), is answered at once and leaves nothing: it neither
/// waits for nor retries on what its own destruction moved, whatever else ends meanwhile.
#[test]
fn a_create_whose_object_is_refused_after_the_domain_was_made_is_refused_at_once_and_leaves_nothing(
) {
    let mem = IoMem::default();
    let mut h = Host::new(&mem);
    let res = h.resource();
    let job = h.child_job([NONE, NONE, NONE, NONE, 0, NONE]);
    let frames = h.w.mm.db.free_count();
    h.look_hook = Some(unrelated_destruction);
    let before = h.looks;
    let r = h
        .dispatch(nr::IODOMAIN_CREATE, [res, 45, job, 0, 0, 0])
        .unwrap();
    h.look_hook = None;
    h.settle_domains();
    assert!(
        matches!(r, Err((Status::Quota | Status::NoMemory, _, _))),
        "the object is refused: {:?}",
        r.err().map(|e| e.0)
    );
    assert!(h.looks - before < 12, "{} looks", h.looks - before);
    assert!(!h.store.unfinished());
    assert_eq!(
        h.w.mm.db.free_count(),
        frames,
        "the domain's frames are back"
    );
    assert!(h.store.domain_of(45).is_none(), "and the device is free");
}

/// A QUOTA that stands (the job is over its limit and nothing of it is being given back) is answered after a bounded number of looks however much unrelated
/// work ends meanwhile: 200 destructions of other devices' domains, one at each look, do not keep it going.
#[test]
fn a_quota_that_stands_is_answered_in_bounded_looks_under_unrelated_churn() {
    let mem = IoMem::default();
    let mut h = Host::new(&mem);
    let res = h.resource();
    let job = h.child_job([NONE, NONE, 1, NONE, NONE, NONE]);
    h.look_hook = Some(unrelated_destruction);
    let before = h.looks;
    let r = h
        .dispatch(nr::IODOMAIN_CREATE, [res, 46, job, 0, 0, 0])
        .unwrap();
    h.look_hook = None;
    assert_eq!(r.err().map(|e| e.0), Some(Status::Quota));
    assert!(
        h.looks - before < 100,
        "{} looks for one refusal",
        h.looks - before
    );
    assert!(
        h.hook_runs < 100,
        "the refusal stood after {} runs",
        h.hook_runs
    );
}

/// Another thread's step at every look: a domain of a device of its own made and closed, 200 times over 16 devices.
fn unrelated_destruction(h: &mut Host<'_>) {
    if h.hook_runs < 200 {
        let res = h.resource();
        let d = h.domain(res, 48 + h.hook_runs % 16);
        h.hook_runs += 1;
        h.close(d);
    }
}

/// A fence that never completes abandons the destruction: its object is TERMINATED all the same (nothing more will be done for it, and a waiter must not
/// sleep for ever).
#[test]
fn an_abandoned_fence_raises_terminated() {
    let mem = IoMem::default();
    let mut h = Host::new(&mem);
    let res = h.resource();
    let d = h.domain(res, 32);
    h.stall = true;
    let _ = h.call(nr::IODOMAIN_DESTROY, [d, 0, 0, 0, 0, 0]);
    assert_eq!(
        h.terminated_raised, 1,
        "TERMINATED rose though the fence did not complete"
    );
    assert_eq!(h.timeouts, vec![Some(32)]);
    h.stall = false;
}

/// More vectors to move than one unit's cap (64 in the kernel, 8 here: the test machine's identity pool is smaller): the unit says it stopped at its cap (`More`), and the units that follow finish the rest, none left naming the
/// identity of an offline hart.
#[test]
fn more_moves_than_one_unit_does_are_all_done() {
    let mem = IoMem::default();
    let mut h = Host::new(&mem);
    let res = h.resource();
    let mut xs = Vec::new();
    'grants: for dev in 40..46u64 {
        let d = h.domain(res, dev);
        for k in 0..100u64 {
            match h.call(nr::IODOMAIN_GRANT_VECTOR, [d, k, 0, 0, 0, 0]) {
                Ok((Some(x), _)) => xs.push(x),
                _ => break 'grants,
            }
        }
    }
    assert!(xs.len() > 24, "enough vectors to move: {}", xs.len());
    // two harts go offline with nothing settled between: their vectors all wait for a retarget
    assert!(evacuate(&mut h, 0));
    assert!(evacuate(&mut h, 1));
    let mut capped_once = false;
    let mut rounds = 0;
    loop {
        let (progress, capped) = kio::device_unit_capped(&mut h, (4, 8, 16, 64));
        capped_once |= capped;
        rounds += 1;
        assert!(rounds < 20, "the units end");
        if !progress {
            break;
        }
    }
    h.settle();
    assert!(
        capped_once,
        "more moves than the cap stopped a unit at its cap"
    );
    for x in xs {
        assert!(
            hart_of(&h, x) >= 2,
            "a vector still names an offline hart's identity"
        );
    }
}

/// A grant refused for the job's vector limit, right after the close of the vector that holds the limit, is not refused: the vector's give-back is the worker's, and
/// the grant waits for it (a bounded wait on its completion) and looks again.
#[test]
fn a_grant_right_after_a_close_at_the_limit_is_not_refused() {
    let mem = IoMem::default();
    let mut h = Host::new(&mem);
    let res = h.resource();
    let job = h.child_job([NONE; 6]);
    assert_eq!(h.set_io_limits(job, kcore::job::UNLIMITED, 1), Status::Ok);
    let d = h
        .ok(nr::IODOMAIN_CREATE, [res, 33, job, 0, 0, 0])
        .0
        .unwrap();
    let (x, _) = h.grant(d, 0);
    assert_eq!(
        h.err(nr::IODOMAIN_GRANT_VECTOR, [d, 1, 0, 0, 0, 0]),
        Status::Quota,
        "at the limit, with nothing being given back, the refusal is final"
    );
    h.worker_held = true;
    h.close(x);
    let waits = h.completion_waits;
    let (y, _) = h.grant(d, 1);
    assert!(
        h.completion_waits > waits,
        "the grant waited for the give-back"
    );
    h.close(y);
    h.close(d);
    h.close(job);
    h.settle_domains();
}

/// ODV1 (the device worker's batches): a domain with more vectors than one unit's cap of revokes (16) is destroyed. TERMINATED rises exactly once on its object,
/// every route is credited and every identity is retired once the worker's units have run (the suite's `device_worker_is_not_starved` grants 22).
#[test]
fn a_domain_with_more_vectors_than_one_batch_is_terminated_once() {
    let mem = IoMem::default();
    let mut h = Host::new(&mem);
    let free_ids = h.ids.free_total();
    let res = h.resource();
    let job = h.child_job([NONE; 6]);
    let d = h
        .ok(nr::IODOMAIN_CREATE, [res, 13, job, 0, 0, 0])
        .0
        .unwrap();
    for k in 0..22u64 {
        let _ = h.grant(d, k);
    }
    h.dispatch(nr::IODOMAIN_DESTROY, [d, 0, 0, 0, 0, 0])
        .expect("handled")
        .expect("destroyed");
    h.settle_domains();
    assert_eq!(
        h.terminated_raised, 1,
        "TERMINATED raised once, on the domain"
    );
    assert_eq!(
        h.vecs.counts().dead,
        0,
        "no route left to credit after the destroy"
    );
    assert_eq!(h.ids.free_total(), free_ids, "every identity retired");
    assert_eq!(vector_usage(&mut h, job).0, Some(0));
}

/// What a grant that did not finish must leave as it found it: the objects, the charges, the interrupt identities, the frames.
fn grant_baseline(h: &Host<'_>) -> (usize, u64, u64, usize) {
    (
        h.w.objs.live(),
        h.w.jobs.usage(JobId::ROOT).unwrap().kernel_bytes,
        h.ids.free_total(),
        h.w.mm.db.free_count(),
    )
}

/// The handle of the vector interrupt object the grant has just made (the only handle in the table whose object is an interrupt of a vector).
fn vector_handle(h: &Host<'_>) -> Option<u64> {
    h.w.handles.handle_values().map(|x| x.0).find(|&x| {
        let obj = h.w.handles.get(Handle(x)).unwrap().obj;
        h.w.objs.with_obj(
            obj,
            |o| matches!(o, ipc::KObj::Interrupt(i) if i.vector.is_some()),
        ) == Some(true)
    })
}

/// ODV3, P14 (ii): the grant's object and the caller's handle are made with no `AIA`, and the attach under it checks the route. The domain destroyed between the
/// two (the route is no longer live): the call is BAD_STATE, the new handle is closed, and nothing is left behind (the objects and charges at baseline once the domain
/// is closed too, every interrupt identity back).
#[test]
fn a_destroy_between_a_grants_object_and_its_attach_answers_bad_state_and_leaks_nothing() {
    let mem = IoMem::default();
    let mut h = Host::new(&mem);
    let res = h.resource();
    let before = grant_baseline(&h);
    let d = h.domain(res, 9);
    h.after_obj_hook = Some(Box::new(move |h| {
        h.ok(nr::IODOMAIN_DESTROY, [d, 0, 0, 0, 0, 0]);
    }));
    assert_eq!(
        h.err(nr::IODOMAIN_GRANT_VECTOR, [d, 0, 0, 0, 0, 0]),
        Status::BadState
    );
    assert!(
        h.after_obj_hook.is_none(),
        "the destroy ran between the two steps"
    );
    assert_eq!(vector_handle(&h), None, "the new handle was closed");
    h.close(d);
    h.settle_domains();
    assert_eq!(grant_baseline(&h), before);
    assert!(h.timeouts.is_empty());
}

/// ODV3, P14 (ii): a thread of the caller that guesses the new handle and closes it before the attach: the object is dead when the route is to name it. The burial ran
/// before the route had the object and did nothing, so the attach finds the object gone and revokes the route as an orphan in its own hold: BAD_STATE, no live route
/// naming a dead object, nothing left behind. (`fault-attach-no-live-check`, the negative control: the dead object is named.)
#[test]
fn a_close_between_a_grants_object_and_its_attach_leaves_no_route_naming_a_dead_object() {
    let mem = IoMem::default();
    let mut h = Host::new(&mem);
    let res = h.resource();
    let before = grant_baseline(&h);
    let d = h.domain(res, 9);
    h.after_obj_hook = Some(Box::new(|h| {
        let x = vector_handle(h).expect("the grant's handle exists");
        h.close(x);
    }));
    assert_eq!(
        h.err(nr::IODOMAIN_GRANT_VECTOR, [d, 0, 0, 0, 0, 0]),
        Status::BadState
    );
    // (the route was revoked as an orphan: the worker completes it, and no route is left live while the domain still is)
    h.settle_domains();
    assert_eq!(
        h.vecs.counts().live,
        0,
        "no live route names the dead object"
    );
    h.close(d);
    h.settle_domains();
    assert_eq!(grant_baseline(&h), before);
    assert!(h.timeouts.is_empty());
}

/// ODV3, P13: the caller's process is told to end while a DMA VMO's frames are taken: the build is given back (`dma_abort`: its frames, its charge and its place in the
/// machine's DMA budget) and nothing is published (BAD_STATE, no object, no handle).
#[test]
fn a_caller_told_to_end_while_a_dma_build_runs_publishes_nothing() {
    let mem = IoMem::default();
    let mut h = Host::new(&mem);
    let res = h.resource();
    let before = grant_baseline(&h);
    let dma_before = h.w.vmos.dma_frames();
    let pages = RANGE_STEP + 1;
    h.kill_at_relax = true;
    assert_eq!(
        h.err(nr::VMO_CREATE_DMA_IN, [res, pages, 0, 0, 0, 0]),
        Status::BadState
    );
    assert!(h.caller_killed, "a step of the build passed a relax");
    h.kill_at_relax = false;
    h.caller_killed = false;
    assert_eq!(
        grant_baseline(&h),
        before,
        "no object, no frames, no charge"
    );
    assert_eq!(h.w.vmos.dma_frames(), dma_before, "the budget has it back");
    // and the caller that is not told to end gets its VMO
    let v = h
        .ok(nr::VMO_CREATE_DMA_IN, [res, pages, 0, 0, 0, 0])
        .0
        .unwrap();
    h.close(v);
}

/// ODV3 (section 6): `vmo_create_physical` runs over the device environment, which has **no address space** (a physical VMO maps nothing at creation: the call cannot
/// reach one, its signature has none): the rows of its error order (the resource, the job, the window, the size, the policy), then a VMO that names the device's pages, with
/// a handle that maps, reads and writes.
#[test]
fn vmo_create_physical_over_the_device_environment_needs_no_address_space() {
    let mem = IoMem::default();
    let mut h = Host::new(&mem);
    let res = h.resource();
    let c = nr::VMO_CREATE_PHYSICAL;
    let (pa, len) = (0x1000_0000u64, 0x2000u64);
    assert_eq!(h.err(c, [0x999, pa, len, 0, 0, 0]), Status::BadHandle);
    let plain = h.ok(nr::VMO_CREATE, [4096, 0, 0, 0, 0, 0]).0.unwrap();
    assert_eq!(h.err(c, [plain, pa, len, 0, 0, 0]), Status::WrongType);
    assert_eq!(
        h.err(c, [res, pa, len, 0x999, 0, 0]),
        Status::BadHandle,
        "the job after the resource"
    );
    assert_eq!(
        h.err(c, [res, 0x2000_0000, len, 0, 0, 0]),
        Status::InvalidArgs,
        "outside every window"
    );
    assert_eq!(
        h.err(c, [res, pa, 0x20_0000, 0, 0, 0]),
        Status::InvalidArgs,
        "past the window's end"
    );
    let objects = h.w.objs.live();
    let v = h.ok(c, [res, pa, len, 0, 0, 0]).0.unwrap();
    assert_eq!(h.w.objs.live(), objects + 1);
    let e = h.w.handles.get(Handle(v)).unwrap();
    assert!(e.rights.contains(Rights::READ) && e.rights.contains(Rights::WRITE));
    assert!(
        !e.rights.contains(Rights(VmoRights::DMA.bits())),
        "not a DMA VMO"
    );
    h.close(v);
    assert_eq!(h.w.objs.live(), objects, "the object goes with its handle");
    assert!(h.timeouts.is_empty());
}

/// The route of the vector interrupt object behind handle `x`.
fn route_of(h: &Host<'_>, x: u64) -> ipc::VectorRef {
    let obj = h.w.handles.get(Handle(x)).unwrap().obj;
    h.w.objs
        .with_obj(obj, |o| match o {
            ipc::KObj::Interrupt(i) => i.vector,
            _ => None,
        })
        .flatten()
        .expect("a vector's object")
}

/// ODV3, P14 (ii): a revoke of the route between the grant's object and its attach (the route is no longer live when the attach looks): BAD_STATE, the new handle is
/// closed (`IoEnv::close_new`), and nothing leaks once the revoke is completed and the domain closed: the objects and the charges at baseline, every identity back.
/// (`fault-grant-keeps-handle`, the negative control: the handle and its object are left.)
#[test]
fn a_revoke_between_a_grants_object_and_its_attach_answers_bad_state_and_leaks_nothing() {
    let mem = IoMem::default();
    let mut h = Host::new(&mem);
    let res = h.resource();
    let before = grant_baseline(&h);
    let d = h.domain(res, 9);
    h.after_obj_hook = Some(Box::new(|h| {
        let x = vector_handle(h).expect("the grant's handle exists");
        let v = route_of(h, x);
        // (another hart's revoke of the route, which has no object yet: `revoke_orphan`'s, under the two tables)
        let _aia = kcore::order::aia_hold();
        let (vecs, mem) = (&mut h.vecs, h.io);
        assert!(h
            .store
            .with_io(&mut h.sim, |s| vecs.revoke_orphan(s, mem, v))
            .is_some());
    }));
    let closes = h.closes_new;
    assert_eq!(
        h.err(nr::IODOMAIN_GRANT_VECTOR, [d, 0, 0, 0, 0, 0]),
        Status::BadState
    );
    assert!(
        h.after_obj_hook.is_none(),
        "the revoke ran between the two steps"
    );
    assert_eq!(
        h.closes_new,
        closes + 1,
        "the refused attach closed the new handle"
    );
    assert_eq!(vector_handle(&h), None, "the new handle was closed");
    h.settle_domains();
    assert_eq!(h.vecs.counts().live, 0);
    h.close(d);
    h.settle_domains();
    assert_eq!(grant_baseline(&h), before);
    assert!(h.timeouts.is_empty());
}

/// What one call took (ODV3's lock counts, the host's model of the kernel's census for these calls): object locks (`OBJ`, `kcore::order::slot_takes`), stretches of
/// the caller's `HT`, holds of the interrupt table (`AIA`), creations, and the creations or closes that went to the room path (the full creation over the registry).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Took {
    obj: u64,
    ht: u64,
    aia: u64,
    creates: u64,
    full: u64,
}

/// `n` alone (no settle), and what it took.
fn counted(h: &mut Host<'_>, n: usize, a: [u64; 6]) -> (ksys::Reply, Took) {
    let (o, t, i, c, f) = (
        kcore::order::slot_takes(),
        kcore::order::ht_takes(),
        kcore::order::aia_takes(),
        h.creates,
        h.full_paths,
    );
    let r = h.dispatch(n, a).expect("a device call");
    let took = Took {
        obj: kcore::order::slot_takes() - o,
        ht: kcore::order::ht_takes() - t,
        aia: kcore::order::aia_takes() - i,
        creates: h.creates - c,
        full: h.full_paths - f,
    };
    h.settle();
    (r, took)
}

/// ODV3 (section 1, 8; ODV0's checks table): the device calls over the `View`-based environment, with the locks each takes counted. No call is given the registry's
/// owner (`IoObj` and `IrqCtx` carry a `View`; the host has no `OBJ0` and the kernel's census checks it), a caller's `HT` is taken **once per handle made** and never
/// inside a hold of the interrupt table (the oracle panics: H4), no creation goes to the room path when there is room, and only a grant (and a destroy, through the
/// worker's revokes) holds `AIA`. The lock-order oracle (`kcore::order`) also checks every object lock against the classes after it.
#[test]
fn device_calls_over_the_view_take_ht_only_to_make_a_handle_and_never_under_aia() {
    let mem = IoMem::default();
    let mut h = Host::new(&mem);
    let res = h.resource();
    let none = |ht: u64, creates: u64| (ht, 0u64, creates, 0u64);
    let shape = |t: Took| (t.ht, if t.aia > 0 { 1 } else { 0 }, t.creates, t.full);
    let (r, t) = counted(&mut h, nr::IODOMAIN_CREATE, [res, 9, 0, 0, 0, 0]);
    let d = r.unwrap().0.unwrap();
    assert_eq!(shape(t), none(1, 1), "iodomain_create: {t:?}");
    let (r, t) = counted(&mut h, nr::VMO_CREATE_DMA_IN, [res, 4, 0, 0, 0, 0]);
    let v = r.unwrap().0.unwrap();
    assert_eq!(shape(t), none(1, 1), "vmo_create_dma_in: {t:?}");
    let (r, t) = counted(&mut h, nr::IODOMAIN_MAP, [d, v, 0, 4, RW, 0]);
    let iova = r.unwrap().0.unwrap();
    assert_eq!(shape(t), none(0, 0), "iodomain_map: {t:?}");
    assert!(
        t.obj <= 2,
        "iodomain_map: the domain and the VMO, one take each: {t:?}"
    );
    let (r, t) = counted(&mut h, nr::IODOMAIN_UNMAP, [d, iova, 4, 0, 0, 0]);
    r.unwrap();
    assert_eq!(shape(t), none(0, 0), "iodomain_unmap: {t:?}");
    assert!(t.obj <= 1, "iodomain_unmap: the domain, one take: {t:?}");
    let (r, t) = counted(&mut h, nr::IODOMAIN_GRANT_VECTOR, [d, 0, 0, 0, 0, 0]);
    let x = r.unwrap().0.unwrap();
    assert_eq!(
        shape(t),
        (1, 1, 1, 0),
        "iodomain_grant_vector: one HT for the handle, outside AIA: {t:?}"
    );
    let (r, t) = counted(&mut h, nr::IODOMAIN_FAULT_READ, [d, 0, 0, 0, 0, 0]);
    assert_eq!(r.unwrap_err().0, Status::ShouldWait);
    assert_eq!(shape(t), none(0, 0), "iodomain_fault_read: {t:?}");
    let (r, t) = counted(
        &mut h,
        nr::VMO_CREATE_PHYSICAL,
        [res, 0x1000_0000, 0x2000, 0, 0, 0],
    );
    let p = r.unwrap().0.unwrap();
    assert_eq!(shape(t), none(1, 1), "vmo_create_physical: {t:?}");
    let (r, t) = counted(&mut h, nr::IODOMAIN_DESTROY, [d, 0, 0, 0, 0, 0]);
    r.unwrap();
    assert_eq!(
        (t.ht, t.creates, t.full),
        (0, 0, 0),
        "iodomain_destroy: {t:?}"
    );
    // an error path: a grant refused by a destroy between its two steps makes the handle and closes it (two stretches of `HT`, neither under `AIA`)
    let d2 = h.domain(res, 10);
    h.after_obj_hook = Some(Box::new(move |h| {
        h.ok(nr::IODOMAIN_DESTROY, [d2, 0, 0, 0, 0, 0]);
    }));
    let ht = kcore::order::ht_takes();
    let closes = h.closes_new;
    assert_eq!(
        h.err(nr::IODOMAIN_GRANT_VECTOR, [d2, 0, 0, 0, 0, 0]),
        Status::BadState
    );
    assert_eq!(h.closes_new, closes + 1);
    assert!(
        kcore::order::ht_takes() - ht >= 2,
        "the insert and the close"
    );
    assert_eq!(h.full_paths, 0, "no creation went to the room path");
    for x in [x, v, p, d, d2] {
        h.close(x);
    }
    h.settle_domains();
    assert!(h.timeouts.is_empty());
}

/// ODV3 follow-up review, finding 1: with no `HT` across a call's steps, a sibling's close of the payer's job handle can come between the call's resolve of the job
/// and the creation that charges it. The call holds a use of the job from the take that resolved it (`ipc_dev::job_held`), so the job's record lives until the
/// object is made and charged to it, and goes only when that object does. (Without the use, the creation charged a job whose record was freed.)
#[test]
fn a_close_of_the_payers_job_handle_during_a_creation_leaves_its_record_until_the_object_goes() {
    let mem = IoMem::default();
    let mut h = Host::new(&mem);
    let res = h.resource();
    let job = h.child_job([NONE; 6]);
    let j = h.job_of(job);
    h.before_create_hook = Some(Box::new(move |h| h.close(job)));
    let v = h
        .ok(
            nr::VMO_CREATE_PHYSICAL,
            [res, 0x1000_0000, 0x2000, job, 0, 0],
        )
        .0
        .unwrap();
    assert!(
        h.before_create_hook.is_none(),
        "the close ran before the creation"
    );
    assert!(
        h.w.jobs.usage(j).is_some_and(|u| u.objects > 0),
        "the job's record lives and pays for the VMO's object"
    );
    h.close(v);
    assert!(h.w.jobs.usage(j).is_none(), "and goes with it");
    assert!(h.timeouts.is_empty());
}

/// ODV3 follow-up review, test gap 7a: every device creation whose hot way answers `Full` goes to the room path (the full creation over the call's registry, no
/// `OBJ0`), which makes the same object and handle: a domain, a DMA VMO, a granted vector (which fires), a physical VMO. Closed, they leave the objects, the charges,
/// the identities and the frames at baseline.
#[test]
fn every_device_creation_falls_back_to_the_room_path_on_full() {
    let mem = IoMem::default();
    let mut h = Host::new(&mem);
    let res = h.resource();
    let before = grant_baseline(&h);
    h.force_full = true;
    let d = h.domain(res, 9);
    let v = h.dma(res, 4);
    let iova = h.map(d, v, 0, 4, RW);
    let (x, _) = h.grant(d, 0);
    assert!(h.signal(9, 0).is_ok());
    assert!(
        h.interrupt_pending(x),
        "the room path's vector object fires"
    );
    let p = h
        .ok(nr::VMO_CREATE_PHYSICAL, [res, 0x1000_0000, 0x2000, 0, 0, 0])
        .0
        .unwrap();
    assert_eq!(h.full_paths, 4, "the four creations took the room path");
    h.force_full = false;
    h.ok(nr::IODOMAIN_UNMAP, [d, iova, 4, 0, 0, 0]);
    for x in [x, p, v, d] {
        h.close(x);
    }
    h.settle_domains();
    assert_eq!(grant_baseline(&h), before);
    assert!(h.timeouts.is_empty());
}

/// The same as `a_close_of_the_payers_job_handle_during_a_creation_leaves_its_record_until_the_object_goes`, for `iodomain_create` and `vmo_create_dma_in` (the
/// re-review's coverage gap): the job handle closed just before the object is made; the domain and the DMA VMO are made and charged to the job, whose record
/// goes only with the last of them.
#[test]
fn a_close_of_the_payers_job_handle_during_a_domain_or_dma_creation_leaves_its_record() {
    let mem = IoMem::default();
    let mut h = Host::new(&mem);
    let res = h.resource();
    for n in [nr::IODOMAIN_CREATE, nr::VMO_CREATE_DMA_IN] {
        let job = h.child_job([NONE; 6]);
        let j = h.job_of(job);
        h.before_create_hook = Some(Box::new(move |h| h.close(job)));
        let a = if n == nr::IODOMAIN_CREATE {
            [res, 9, job, 0, 0, 0]
        } else {
            [res, 4, job, 0, 0, 0]
        };
        let x = h.ok(n, a).0.unwrap();
        assert!(
            h.before_create_hook.is_none(),
            "the close ran before the creation"
        );
        assert!(
            h.w.jobs.usage(j).is_some_and(|u| u.objects > 0),
            "call {n}: the job's record lives and pays for the object"
        );
        h.close(x);
        h.settle_domains();
        assert!(
            h.w.jobs.usage(j).is_none(),
            "call {n}: the record goes with it"
        );
    }
    assert!(h.timeouts.is_empty());
}

/// IOL5: the last handle of a domain with 130 granted vectors: the destruction's first step clears the enable bits 64 a hold with an interrupt window between (three holds,
/// and a window after each but the last, at least two), the windows find the domain refusing a second destroyer and offering the device worker nothing, and everything
/// comes back.
#[test]
fn closing_a_domain_with_many_vectors_takes_its_holds_in_windows_and_leaves_nothing() {
    let mem = IoMem::default();
    // (a handle table for 130 interrupt objects)
    let mut h = Host::with_world(&mem, common::world_with_frames(256, 2048));
    let res = h.resource();
    let job = h.child_job([NONE; 6]);
    let d = h.ok(nr::IODOMAIN_CREATE, [res, 7, job, 0, 0, 0]).0.unwrap();
    let mut irqs = vec![];
    for k in 0..130 {
        irqs.push(h.grant(d, k).0);
    }
    assert_eq!(h.store.stats().vectors, 130);
    let before = h.probes;
    h.close(d);
    assert!(
        h.probes - before >= 2,
        "{} windows for 130 vectors",
        h.probes - before
    );
    for i in irqs {
        h.close(i);
    }
    assert_eq!(h.store.stats().vectors, 0, "no vector is left counted");
    // (the device can be claimed again)
    let d2 = h.domain(res, 7);
    h.close(d2);
    assert!(h.timeouts.is_empty());
}

/// IOL6: a map whose range goes above the allocator's first chunk (128 MiB of the window; the interrupt window takes 8 MiB of it) is charged the chunk it
/// makes, in the domain's job's kernel bytes, before anything is changed: with the limit one byte short of the record, the tables and the chunk, it is QUOTA and
/// the job, the I/O pages, the VMO's holders and the frames are as they were; with the byte it maps, the address is in the second chunk, and the chunk is
/// credited when the domain is destroyed.
#[test]
fn a_map_above_the_made_chunks_is_charged_its_chunks_and_a_refusal_changes_nothing() {
    use kcore::iodomain::{
        chunk_need, table_prepay, IOVA_CHUNK_BYTES, IOVA_GROUP_BYTES, MAPPING_BYTES,
    };
    const PAGES: u64 = 30_721; // from page 2048 of the window: one page into the second chunk
    let mem = IoMem::default();
    let mut h = Host::with_world(&mem, world_with_frames(64, 40_000));
    h.w.vmos.set_dma_total_cap(40_000);
    let res = h.resource();
    let job = h.child_job([NONE; 6]);
    let j = h.job_of(job);
    let free = h.w.mm.db.free_count();
    let nothing = h.kernel_bytes(j);
    let d = h.ok(nr::IODOMAIN_CREATE, [res, 7, job, 0, 0, 0]).0.unwrap();
    let v = h
        .ok(nr::VMO_CREATE_DMA_IN, [res, PAGES, job, 0, 0, 0])
        .0
        .unwrap();
    let base = h.kernel_bytes(j);
    let (chunks, groups) = chunk_need(PAGES);
    let chunk_bytes = IOVA_CHUNK_BYTES * chunks as u64 + IOVA_GROUP_BYTES * groups as u64;
    let rest = MAPPING_BYTES + table_prepay(PAGES) * 4096;
    let set_kernel_bytes = |h: &mut Host<'_>, kb: u64| {
        let u = UNLIMITED;
        let rec: Vec<u8> = [u, u, u, u, u, u, kb, u, 0, 0, u, u]
            .iter()
            .flat_map(|x| x.to_le_bytes())
            .collect();
        h.w.poke(BASE, &rec);
        h.ok(nr::JOB_SET_LIMITS, [job, BASE, rec.len() as u64, 0, 0, 0]);
    };
    set_kernel_bytes(&mut h, base + rest + chunk_bytes - 1);
    let refs = h.w.vmos.refs(h.vmo_id(v));
    let frames = h.w.mm.db.free_count();
    let st = h.err(nr::IODOMAIN_MAP, [d, v, 0, PAGES, 1, 0]);
    assert_eq!(st, Status::Quota, "the chunk's bytes do not fit");
    assert_eq!(h.kernel_bytes(j), base, "nothing is charged");
    assert_eq!(h.io_used(j), 0);
    assert_eq!(h.w.vmos.refs(h.vmo_id(v)), refs, "no hold is left");
    assert_eq!(h.w.mm.db.free_count(), frames, "no frame is taken");
    set_kernel_bytes(&mut h, base + rest + chunk_bytes);
    let iova = h.map(d, v, 0, PAGES, 1);
    assert_eq!(
        iova,
        (1 << 40) + 2048 * 4096,
        "from the bottom of the DMA part, into the second chunk"
    );
    assert!(
        h.kernel_bytes(j) >= base + IOVA_CHUNK_BYTES,
        "the chunk stays charged while the domain lives"
    );
    h.ok(nr::IODOMAIN_UNMAP, [d, iova, PAGES, 0, 0, 0]);
    assert!(
        h.kernel_bytes(j) >= base + IOVA_CHUNK_BYTES,
        "an unmap keeps the chunk (a later map reuses it)"
    );
    h.close(d);
    h.close(v);
    assert_eq!(
        h.kernel_bytes(j),
        nothing,
        "the chunk is credited with the domain"
    );
    h.close(job);
    assert_eq!(h.w.mm.db.free_count(), free, "every frame is back");
    assert!(h.timeouts.is_empty());
}
