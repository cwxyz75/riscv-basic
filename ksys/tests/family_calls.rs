//! T305 B: the VMO calls over a store per family (`kcore::vmofam::Families`), as the kernel runs them: each VMO a family of its own, a call
//! reaching its VMO through its family's section and a copy through the user buffer faulting under the buffer's family (by the region's key),
//! never the other's. A VMO looked up in the wrong family's store is not found (BAD_HANDLE), so these rows fail if a call reaches a VMO
//! through a section that is not its family's. The frames the families hold are what the frame database handed out, and when the handles
//! go every family the calls made goes with them.
use abi::status::Status;
use abi::syscall as nr;
use kcore::aspace::AddressSpace;
use kcore::frame::FrameDb;
use kcore::handle::HandleTable;
use kcore::ipc::KObj;
use kcore::job::{JobId, Jobs};
use kcore::pagetable::{PageTable, Perms};
use kcore::vmofam::{Families, MemAccess};
use kcore::Mm;
use ksys::{ipc_call, job_call, vmo_call, Ctx, Faults, Reply};

mod common;
use common::{narrow_call, FakeMem, BASE, WINDOWS};

struct FW {
    objs: kcore::ipc::KOwned,
    handles: HandleTable,
    mm: Mm<FakeMem>,
    fams: Families,
    jobs: Jobs,
    aspace: AddressSpace,
    job_sched: kcore::jobsched::JobSchedTable,
    /// The user buffer's VMO (a family of its own).
    buffer: u64,
}

fn fworld() -> FW {
    let mut mm = Mm {
        db: FrameDb::new(3000, 400),
        mem: FakeMem::default(),
    };
    let kernel = PageTable::new(&mut mm).unwrap();
    let mut aspace = AddressSpace::new(PageTable::new_with_kernel_half(&mut mm, &kernel).unwrap());
    let mut fams = Families::new();
    fams.ensure_zero(&mut mm);
    let mut jobs = Jobs::new();
    let buffer = {
        let mut acc = fams.access(&mut mm, &mut jobs);
        let f = acc.fresh().unwrap();
        let rw = f.vmos.create(f.jobs, 16).id;
        let vr_rw = f.vmos.vr(rw);
        aspace
            .map_region(f.vmos, BASE, 16, vr_rw, 0, Perms::RW.user())
            .unwrap();
        rw
    };
    FW {
        objs: ksys::host_kobjs(),
        handles: HandleTable::new(64),
        mm,
        fams,
        jobs,
        aspace,
        job_sched: kcore::jobsched::JobSchedTable::new(),
        buffer,
    }
}

impl FW {
    fn call(&mut self, n: usize, a: [u64; 6]) -> Reply {
        if let Some(r) = narrow_call(
            self.objs.cx(),
            &mut self.handles,
            JobId::ROOT,
            Faults::default(),
            &mut self.jobs,
            n,
            a,
            None,
        ) {
            return r;
        }
        let mut c = Ctx {
            objs: self.objs.cx(),
            handles: ksys::Handles::exclusive(&mut self.handles),
            job: JobId::ROOT,
            aspace: &mut self.aspace,
            mem: &mut self.fams.access(&mut self.mm, &mut self.jobs),
            faults: Faults::default(),
            timer: Default::default(),
            job_sched: &self.job_sched,
            windows: &WINDOWS,
            defer_out: false,
            deferred: None,
            lent: None,
        };
        ipc_call(n, a, &mut c)
            .or_else(|| vmo_call(n, a, &mut c))
            .or_else(|| job_call(n, a, &mut c))
            .expect("handled")
    }
    fn ok(&mut self, n: usize, a: [u64; 6]) -> (Option<u64>, Option<u64>) {
        self.call(n, a).expect("succeeds")
    }
    /// `object_get_info`'s VMO record of `h` (AC5), the VMO read under its own family's section.
    fn vmo_record(&mut self, h: u64) -> Result<abi::info::VmoInfo, Status> {
        let procs = ksys::ProcTable::new();
        let machine = common::WorldMachine {
            sched: &self.job_sched,
        };
        let mut rec = [0u8; abi::info::MAX_BYTES];
        ksys::info_record(
            abi::Handle(h),
            abi::info::VMO,
            &mut ksys::InfoCtx {
                objs: self.objs.cx(),
                handles: &self.handles,
                procs: Some(&procs),
                mem: &mut self.fams.access(&mut self.mm, &mut self.jobs),
                machine: &machine,
            },
            &mut rec,
        )?;
        Ok(abi::info::VmoInfo::from_bytes(&rec))
    }
    fn poke(&mut self, at: u64, d: &[u8]) {
        let mut acc = self.fams.access(&mut self.mm, &mut self.jobs);
        kcore::usercopy::copy_to_user_in(&mut self.aspace, &mut acc, at, d).unwrap();
    }
    fn peek(&mut self, at: u64, n: usize) -> Vec<u8> {
        let mut acc = self.fams.access(&mut self.mm, &mut self.jobs);
        kcore::usercopy::copy_from_user_in(&mut self.aspace, &mut acc, at, n).unwrap()
    }
    /// The frames in use are the families' (and the zero frame, and the tables): none is held by no family.
    fn balanced(&mut self, tables: usize) {
        let (t, transit) = self.fams.totals();
        assert_eq!(transit, 0);
        let used = self.mm.db.total() - self.mm.db.free_count();
        assert_eq!(
            used as u64,
            t.frames + 1 + tables as u64,
            "frames in use = the families' + the zero frame + the tables"
        );
    }
    /// What the kernel does after a call: the VMOs whose last handle went are released, each in its family.
    fn cleanup(&mut self) {
        for o in self.objs.cx().take_cleanups() {
            if let KObj::Vmo(id, _) = o {
                let mut acc = self.fams.access(&mut self.mm, &mut self.jobs);
                let f = acc.fam(id);
                let _ = f.vmos.release(f.mm, f.jobs, id.id);
            }
        }
    }
}

#[test]
fn every_vmo_is_a_family_and_the_calls_reach_it_through_its_own() {
    let mut w = fworld();
    assert_eq!(w.fams.count(), 1, "the buffer's family");
    let v = w.ok(nr::VMO_CREATE, [2 * 4096, 0, 0, 0, 0, 0]).0.unwrap();
    let u = w.ok(nr::VMO_CREATE, [4096, 0, 0, 0, 0, 0]).0.unwrap();
    assert_eq!(w.fams.count(), 3, "a family per VMO made");
    // a write from the buffer (its family) into v (its own), across a page boundary; a read back into another part of the buffer
    w.poke(BASE, b"vmo data");
    w.ok(nr::VMO_WRITE, [v, 4090, BASE, 8, 0, 0]);
    w.ok(nr::VMO_READ, [v, 4090, BASE + 0x100, 8, 0, 0]);
    assert_eq!(w.peek(BASE + 0x100, 8), b"vmo data");
    // u is not v: its pages are its own
    w.ok(nr::VMO_READ, [u, 0, BASE + 0x200, 8, 0, 0]);
    assert_eq!(
        w.peek(BASE + 0x200, 8),
        [0u8; 8],
        "a page nobody wrote reads as zeros"
    );
    // a commit in u's family
    w.ok(nr::VMO_COMMIT, [u, 0, 4096, 0, 0, 0]);
    assert_eq!(Some(w.vmo_record(u).unwrap().size), Some(4096));
    let tables = w.aspace.table().table_frames(&w.mm.mem, false) as usize;
    // (the kernel table's frames, made apart from the space's)
    let kernel_tables =
        w.mm.db.total() - w.mm.db.free_count() - 1 - tables - w.fams.totals().0.frames as usize;
    w.balanced(tables + kernel_tables);
    // the handles go: each VMO's family goes with it, the buffer's stays
    w.ok(nr::HANDLE_CLOSE, [v, 0, 0, 0, 0, 0]);
    w.ok(nr::HANDLE_CLOSE, [u, 0, 0, 0, 0, 0]);
    w.cleanup();
    {
        // (a family left empty goes when the next section starts)
        let mut acc = w.fams.access(&mut w.mm, &mut w.jobs);
        let _ = common::fam_by_id(&mut acc, w.buffer);
    }
    assert_eq!(w.fams.count(), 1, "only the buffer's family is left");
    assert_eq!(w.fams.vmo_count(), 1);
    w.balanced(tables + kernel_tables);
    assert_eq!(w.vmo_record(v).unwrap_err(), Status::BadHandle);
}

/// A family's DMA share (T305 B): a DMA VMO larger than the machine's backstop is out of range (INVALID_ARGS), and one that fits the backstop
/// but not what the other families left is NO_MEMORY, as it was with one store (`dma_runs_are_allocated_and_freed_repeatedly`).
#[test]
fn a_dma_build_past_what_other_families_hold_is_no_memory_not_out_of_range() {
    use kcore::aspace::VmoError;
    let cap = abi::limits::MAX_DMA_TOTAL_PAGES;
    let mut mm = Mm {
        db: FrameDb::new(3000, 400),
        mem: FakeMem::default(),
    };
    let mut fams = Families::new();
    let mut jobs = Jobs::new();
    let mut acc = fams.access(&mut mm, &mut jobs);
    let f = acc.fresh().unwrap();
    let held = f
        .vmos
        .dma_begin(f.jobs, cap - 10, JobId::ROOT, f.vmos.host_uids(1))
        .unwrap();
    let f = acc.fresh().unwrap();
    assert!(
        matches!(
            f.vmos
                .dma_begin(f.jobs, 11, JobId::ROOT, f.vmos.host_uids(1)),
            Err(VmoError::NoMemory)
        ),
        "past what the other family left"
    );
    assert!(
        matches!(
            f.vmos
                .dma_begin(f.jobs, cap + 1, JobId::ROOT, f.vmos.host_uids(1)),
            Err(VmoError::OutOfRange)
        ),
        "past the backstop"
    );
    let ten = f
        .vmos
        .dma_begin(f.jobs, 10, JobId::ROOT, f.vmos.host_uids(1))
        .unwrap();
    f.vmos.dma_abort(f.mm, f.jobs, ten);
    let hid = held.family_id();
    let f = acc.family_of(kcore::aspace::VmoRef { id: hid, uid: 0 });
    f.vmos.dma_abort(f.mm, f.jobs, held);
}
