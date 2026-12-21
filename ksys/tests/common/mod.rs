//! A fake machine for the ksys tests: the kernel's real address space, usercopy and job ledger over a Vec-backed PhysMem.
#![allow(dead_code)]
use abi::rights::Rights;
use abi::status::Status;
use abi::syscall as nr;
use kcore::aspace::{AddressSpace, Vmos};
use kcore::frame::{FrameDb, Pfn};
use kcore::handle::HandleTable;
use kcore::ipc::Kobjs;
use kcore::ipc::{self, KObj};
use kcore::job::JobId;
use kcore::job::Resource;
use kcore::object::{ObjId, Object};
use kcore::pagetable::{PageTable, Perms, PhysMem};
use kcore::Mm;
use ksys::{ipc_call, job_call, obj_call, vmo_call, Ctx, Faults, JobCtx, ObjCtx, Reply};
use std::collections::HashMap;

pub mod aread_rig;
pub mod iohost;
pub mod procs;

/// Physical memory as a map from frame number to 512 words, created on demand (the kernel's direct map, on the host).
#[derive(Default)]
pub struct FakeMem {
    frames: HashMap<Pfn, Box<[u64; 512]>>,
    /// Every frame read or written since the audit last looked (T176 4: each must be one the frame database manages, so a wild physical access cannot pass).
    touched: std::cell::RefCell<std::collections::HashSet<Pfn>>,
}

impl FakeMem {
    pub fn take_touched(&self) -> Vec<Pfn> {
        self.touched.borrow_mut().drain().collect()
    }
}

/// Non-zero while the fake machine allocates for itself (a failing or counting allocator does not count it: `failalloc`, `record_bytes.rs`).
pub use failalloc::EXEMPT;

impl PhysMem for FakeMem {
    fn read_u64(&self, pa: u64) -> u64 {
        EXEMPT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        self.touched.borrow_mut().insert(pa >> 12);
        EXEMPT.fetch_sub(1, std::sync::atomic::Ordering::Relaxed);
        self.frames
            .get(&(pa >> 12))
            .map_or(0xdead_beef_dead_beef, |f| f[((pa & 0xfff) / 8) as usize])
    }
    fn write_u64(&mut self, pa: u64, value: u64) {
        // (the fake machine's own allocation of a frame's words is not the code under test: the allocation-failure sweep must not fail it)
        EXEMPT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        self.touched.borrow_mut().insert(pa >> 12);
        self.frames
            .entry(pa >> 12)
            .or_insert_with(|| Box::new([0; 512]))[((pa & 0xfff) / 8) as usize] = value;
        EXEMPT.fetch_sub(1, std::sync::atomic::Ordering::Relaxed);
    }
}

/// A user page range mapped read-write (16 pages, lazily backed) and one mapped read-only page.
pub const BASE: u64 = 0x1_0000;
pub const RO: u64 = 0x20_0000;

pub struct World {
    pub objs: kcore::ipc::KOwned,
    pub handles: HandleTable,
    pub mm: Mm<FakeMem>,
    pub vmos: Vmos,
    pub jobs: kcore::job::Jobs,
    pub aspace: AddressSpace,
    pub job: JobId,
    pub faults: Faults,
    pub job_sched: kcore::jobsched::JobSchedTable,
    /// Device-domain objects that died in `cleanup_keep`, for the IOMMU harness (`iohost::Host::settle`) to destroy (IOMMU6).
    pub io_dead: Vec<kcore::ipc::IoDomainObj>,
    /// The vectors whose interrupt object `cleanup_keep` found dead (IOMMU7): the device-domain host revokes them.
    pub vec_dead: Vec<kcore::ipc::VectorRef>,
    /// Frames a harness took for itself (the IOMMU's directory, queues and quarantine table): `frame_accounting` counts them.
    pub extra_frames: usize,
    /// `call` makes a big read as the kernel does (OD161): claimed with `defer_out`, copied out, then committed (`finish`).
    pub defer_reads: bool,
}

pub fn world_with(handles: usize) -> World {
    world_with_frames(handles, 400)
}

/// `world_with` with `frames` managed frames (a small number makes the commits run out of memory: the rollback paths).
pub fn world_with_frames(handles: usize, frames: usize) -> World {
    let mut mm = Mm {
        db: FrameDb::new(3000, frames),
        mem: FakeMem::default(),
    };
    let kernel = PageTable::new(&mut mm).unwrap();
    let mut aspace = AddressSpace::new(PageTable::new_with_kernel_half(&mut mm, &kernel).unwrap());
    let mut vmos = Vmos::new();
    let mut jobs = kcore::job::Jobs::new();
    // (the heads made now, in setup: the ledger makes them at the first reach, and no call under test may be the one that allocates them)
    let _ = jobs.heads_shared();
    let rw = vmos.create(&mut jobs, 16).id;
    let vr_rw = vmos.vr(rw);
    aspace
        .map_region(&mut vmos, BASE, 16, vr_rw, 0, Perms::RW.user())
        .unwrap();
    let ro = vmos.create(&mut jobs, 1).id;
    let vr_ro = vmos.vr(ro);
    aspace
        .map_region(&mut vmos, RO, 1, vr_ro, 0, Perms::R.user())
        .unwrap();
    // (KLIM12: the CPU accounting records are the ledger's slots', as the kernel's are: a charge counts in the jobs above)
    let job_sched = kcore::jobsched::JobSchedTable::over(&jobs);
    World {
        objs: ksys::host_kobjs(),
        handles: HandleTable::new(handles),
        mm,
        vmos,
        jobs,
        aspace,
        job: JobId::ROOT,
        faults: Faults::default(),
        job_sched,
        io_dead: Vec::new(),
        vec_dead: Vec::new(),
        extra_frames: 0,
        defer_reads: false,
    }
}

/// The device windows of QEMU `virt`'s tree minus what the kernel drives (the host tests' fixed table: the RTC page and the eight virtio slots).
pub const WINDOWS: [(u64, u64); 2] = [(0x10_1000, 0x10_2000), (0x1000_1000, 0x1000_9000)];

pub fn world() -> World {
    world_with(64)
}

impl World {
    pub fn call(&mut self, n: usize, a: [u64; 6]) -> Option<Reply> {
        if !self.defer_reads {
            return self.call_split(n, a, None, false).0;
        }
        // (the kernel's loop, `trap.rs`: socket bytes another read took in between are claimed again)
        loop {
            let (r, d) = self.call_split(n, a, None, true);
            let Some(d) = d else {
                return r;
            };
            if let Some(r) = self.finish(d) {
                return Some(r);
            }
        }
    }
    /// The rest of a deferred read, as the kernel's `finish_read` does it: the copy out (in pieces of 16 KiB), then the commit; a failed copy ends the
    /// read with nothing taken. `None`: socket bytes claimed were taken by another read in between.
    pub fn finish(&mut self, d: ksys::Deferred) -> Option<Reply> {
        if let Err(e) = self.copy_out(&d) {
            self.abort(d);
            return Some(Err((e, None, None)));
        }
        self.commit(d)
    }
    /// The copy of a deferred read, alone (a test puts something between it and the commit).
    pub fn copy_out(&mut self, d: &ksys::Deferred) -> Result<(), Status> {
        let mut at = 0;
        let len = d.data().len();
        while at < len {
            let n = (16 * 1024).min(len - at);
            ksys::deferred_copy(
                &mut self.aspace,
                &mut kcore::vmofam::Single::new(&mut self.mm, &mut self.vmos, &mut self.jobs),
                d,
                at,
                n,
            )?;
            at += n;
        }
        Ok(())
    }
    /// The commit of a deferred read, alone. `None`: moved (socket bytes).
    pub fn commit(&mut self, d: ksys::Deferred) -> Option<Reply> {
        match ksys::deferred_commit(
            &mut self.objs.cx(),
            &mut self.handles,
            &mut self.aspace,
            &mut kcore::vmofam::Single::new(&mut self.mm, &mut self.vmos, &mut self.jobs),
            d,
            &mut None,
        ) {
            ksys::Committed::Done(r) => Some(r),
            ksys::Committed::Moved => None,
        }
    }
    /// A deferred read ended with nothing taken (its copy failed, or its caller was killed).
    pub fn abort(&mut self, d: ksys::Deferred) {
        ksys::deferred_abort(&mut self.objs.cx(), d);
    }
    /// The call as the kernel runs a big message call: its bytes copied in beforehand (`staged`), its copy-out left to the caller (`defer_out`).
    pub fn call_split(
        &mut self,
        n: usize,
        a: [u64; 6],
        staged: Option<ksys::Staged>,
        defer_out: bool,
    ) -> (Option<Reply>, Option<ksys::Deferred>) {
        // (the kernel's order, `trap.rs`, T304: the calls that touch no memory over the handles alone, then the ledger's calls over the ledger
        // alone, then everything else over the whole machine)
        if let Some(r) = narrow_call(
            self.objs.cx(),
            &mut self.handles,
            self.job,
            self.faults,
            &mut self.jobs,
            n,
            a,
            staged,
        ) {
            return (Some(r), None);
        }
        if n == nr::OBJECT_GET_INFO {
            // (AC5: over the process table in the kernel; this world has none, so the topics that read one see no live thread)
            let procs = ksys::ProcTable::new();
            let machine = WorldMachine {
                sched: &self.job_sched,
            };
            let r = ksys::object_get_info_in(
                &a,
                &mut ksys::InfoCtx {
                    objs: self.objs.cx(),
                    handles: &self.handles,
                    procs: Some(&procs),
                    mem: &mut kcore::vmofam::Single::new(
                        &mut self.mm,
                        &mut self.vmos,
                        &mut self.jobs,
                    ),
                    machine: &machine,
                },
                &mut self.aspace,
            )
            .map_err(|s| (s, None, None));
            return (Some(r), None);
        }
        let mut c = Ctx {
            objs: self.objs.cx(),
            handles: ksys::Handles::exclusive(&mut self.handles),
            job: self.job,
            aspace: &mut self.aspace,
            mem: &mut kcore::vmofam::Single::new(&mut self.mm, &mut self.vmos, &mut self.jobs),
            faults: self.faults,
            timer: Default::default(),
            job_sched: &self.job_sched,
            windows: &WINDOWS,
            defer_out,
            deferred: None,
            lent: None,
        };
        let r = ipc_call(n, a, &mut c)
            .or_else(|| vmo_call(n, a, &mut c))
            .or_else(|| job_call(n, a, &mut c));
        (r, c.deferred.take())
    }
    pub fn ok(&mut self, n: usize, a: [u64; 6]) -> (Option<u64>, Option<u64>) {
        self.call(n, a).expect("handled").expect("succeeds")
    }
    pub fn err(&mut self, n: usize, a: [u64; 6]) -> Status {
        self.call(n, a).expect("handled").expect_err("fails").0
    }
    pub fn pair(&mut self, n: usize) -> (u64, u64) {
        let (x, y) = self.ok(n, [0; 6]);
        (x.unwrap(), y.unwrap())
    }
    pub fn poke(&mut self, at: u64, d: &[u8]) {
        kcore::usercopy::copy_to_user(
            &mut self.aspace,
            &mut self.mm,
            &mut self.vmos,
            &mut self.jobs,
            at,
            d,
        )
        .unwrap();
    }
    pub fn peek(&mut self, at: u64, n: usize) -> Vec<u8> {
        kcore::usercopy::copy_from_user(
            &mut self.aspace,
            &mut self.mm,
            &mut self.vmos,
            &mut self.jobs,
            at,
            n,
        )
        .unwrap()
    }
    /// A duplicate of `h` with exactly `rights`.
    pub fn narrow(&mut self, h: u64, rights: Rights) -> u64 {
        self.ok(nr::HANDLE_DUPLICATE, [h, u64::from(rights.0), 0, 0, 0, 0])
            .0
            .unwrap()
    }
}

/// The machine under `object_get_info` in this world: four harts, and each job's CPU time from the world's scheduling table (at time 0).
pub struct WorldMachine<'a> {
    pub sched: &'a kcore::jobsched::JobSchedTable,
}

impl ksys::Machine for WorldMachine<'_> {
    fn shootdown_batch(
        &mut self,
        _cell: &klock::aslock::AsCell,
        _batch: &kcore::unmapbatch::UnmapBatch,
        _remote: bool,
    ) -> usize {
        0
    }
    fn harts_online(&self) -> u64 {
        4
    }
    fn job_subtree_cpu_ns(&self, job: JobId) -> u64 {
        self.sched.cpu(job.index())
    }
    fn job_rt_used(&self, job: JobId) -> u64 {
        self.sched.rt_used(job.index(), 0)
    }
}

impl World {
    /// The record `object_get_info(h, topic, ..)` (AC5) copies out, whole: the kernel's own code (`ksys::info_record`), with no process table (the
    /// topics that read one see no live thread). The copy itself is `info_calls.rs`'s business.
    pub fn info(&mut self, h: u64, topic: u64) -> Result<Vec<u8>, Status> {
        let procs = ksys::ProcTable::new();
        let machine = WorldMachine {
            sched: &self.job_sched,
        };
        let mut rec = [0u8; abi::info::MAX_BYTES];
        let len = ksys::info_record(
            abi::Handle(h),
            topic,
            &mut ksys::InfoCtx {
                objs: self.objs.cx(),
                handles: &self.handles,
                procs: Some(&procs),
                mem: &mut kcore::vmofam::Single::new(&mut self.mm, &mut self.vmos, &mut self.jobs),
                machine: &machine,
            },
            &mut rec,
        )?;
        Ok(rec[..len].to_vec())
    }
    pub fn job_record(&mut self, h: u64) -> Result<abi::info::JobInfo, Status> {
        self.info(h, abi::info::JOB)
            .map(|b| abi::info::JobInfo::from_bytes(&b))
    }
    pub fn vmo_record(&mut self, h: u64) -> Result<abi::info::VmoInfo, Status> {
        self.info(h, abi::info::VMO)
            .map(|b| abi::info::VmoInfo::from_bytes(&b))
    }
    pub fn basic_record(&mut self, h: u64) -> Result<abi::info::HandleBasic, Status> {
        self.info(h, abi::info::HANDLE_BASIC)
            .map(|b| abi::info::HandleBasic::from_bytes(&b))
    }
    /// The JOB record of `h` as the pairs the removed `job_info(job, which)` gave (`which` 0 to 15), for the assertions that moved here with it.
    pub fn job_pair(&mut self, h: u64, which: u64) -> (Option<u64>, Option<u64>) {
        let r = self.job_record(h).expect("the JOB record");
        job_pair_of(&r, which)
    }
}

/// The pair the removed `job_info(job, which)` gave, read from the JOB record.
pub fn job_pair_of(r: &abi::info::JobInfo, which: u64) -> (Option<u64>, Option<u64>) {
    let (u, l) = match which {
        0 => (r.processes_used, r.processes_limit),
        1 => (r.threads_used, r.threads_limit),
        2 => (r.pages_used, r.pages_limit),
        3 => (r.jobs_used, r.jobs_limit),
        4 => (r.objects_used, r.objects_limit),
        5 => (r.ipc_bytes_used, r.ipc_bytes_limit),
        6 => (r.max_prio, r.rt_budget),
        7 => (r.processors, r.processors),
        8 => (r.kernel_bytes_used, r.kernel_bytes_limit),
        9 => (r.rt_used, r.rt_budget),
        10 => (r.cpu_ns, 0),
        11 => (r.regions_limit, r.regions_limit),
        12 => (r.io_pages_used, r.io_pages_limit),
        13 => (r.io_vectors_used, r.io_vectors_limit),
        14 => (r.large_pages_used, r.large_pages_limit),
        15 => (r.nonpaged, r.nonpaged_own),
        _ => panic!("no such reading {which}"),
    };
    (Some(u), Some(l))
}

/// The calls that touch no memory, as the kernel runs them (T304): over the handles alone (`ObjCtx`), else over the ledger alone (`JobCtx`). No
/// `Mm`, no `Vmos` and no address space is in reach here. `None`: not one of them (the call over memory; a staged write is always one).
#[allow(clippy::too_many_arguments)]
pub fn narrow_call(
    objs: Kobjs<'_>,
    handles: &mut HandleTable,
    job: JobId,
    faults: Faults,
    jobs: &mut kcore::job::Jobs,
    n: usize,
    a: [u64; 6],
    staged: Option<ksys::Staged>,
) -> Option<Reply> {
    let mut o = ObjCtx {
        objs,
        handles: ksys::Handles::exclusive(handles),
        job,
        faults,
        timer: Default::default(),
    };
    if let Some(r) = obj_call(n, a, &mut o) {
        return Some(r);
    }
    let call = ksys::ledger_call_of(n, staged)?;
    let mut c = JobCtx {
        o,
        jobs,
        lent: None,
    };
    Some(ksys::ledger_call(call, a, &mut c))
}

// ---- the audits the fuzzer and the allocation-failure sweep share ----

/// What the kernel does after a call: free what died (a VMO's pages, a job's ledger record) and sweep what nothing can reach.
pub fn cleanup(w: &mut World) {
    cleanup_keep(w);
    drain_answer(&mut w.objs.cx());
}

/// The answer a section collected (the threads to wake, the ports that changed), taken and given back: what the kernel does at the end of every section.
pub fn drain_answer(objs: &mut kcore::ipc::Kobjs) -> Vec<u64> {
    let n = objs.take_notify();
    let woken: Vec<u64> = n.threads.iter().copied().collect();
    objs.recycle_notify(n);
    woken
}

/// `cleanup`'s work, without taking the answer.
pub fn cleanup_keep(w: &mut World) {
    for round in 0..3 {
        let mut any = false;
        while let Some(o) = w.objs.cx().take_cleanup() {
            any = true;
            match o {
                KObj::Vmo(id, _) => {
                    let _ = w.vmos.release(&mut w.mm, &mut w.jobs, id.id);
                }
                KObj::Job(j) => {
                    assert!(
                    ipc::job_object_gone(&mut w.objs.cx(), &mut w.jobs, &j).is_none(),
                    "no exception channel in this world (JBO2: the end would be the destroyer's to close)"
                );
                }
                KObj::IoDomain(d) => w.io_dead.push(d),
                KObj::Interrupt(i) => {
                    if let Some(v) = i.vector {
                        w.vec_dead.push(v);
                    }
                }
                _ => {}
            }
        }
        if !any && round > 0 {
            break;
        }
        if round == 0 && w.objs.needs_sweep() {
            // (JBO1: a job object held by its structure reference is a root, as the kernel's sweep counts it)
            let roots: Vec<ObjId> = w
                .handles
                .objects()
                .chain(w.jobs.heads().held_objects_whole_table())
                .collect();
            w.objs.cx().sweep(&roots);
        }
    }
}

/// Every audit; the first problem found.
pub fn audit(w: &mut World) -> Result<(), String> {
    w.mm.db.audit()?;
    for pfn in w.mm.mem.take_touched() {
        if !w.mm.db.is_managed(pfn) {
            return Err(format!(
                "frame {pfn:#x} was read or written but the frame database does not manage it"
            ));
        }
    }
    for o in w.handles.objects() {
        if !w.objs.is_alive(o) {
            return Err(format!("a handle names the dead object {o:?}"));
        }
    }
    // references: handles plus what live objects hold
    let ids = w.objs.live_ids();
    let mut counts: Vec<(ObjId, u32)> = ids.iter().map(|&i| (i, 0)).collect();
    let bump = |counts: &mut Vec<(ObjId, u32)>, o: ObjId| {
        if let Some(c) = counts.iter_mut().find(|(i, _)| *i == o) {
            c.1 += 1;
        }
    };
    for o in w.handles.objects() {
        bump(&mut counts, o);
    }
    // (JBO1: a job object's structure reference on itself, held while its job has a process or a live child job object)
    for o in w.jobs.heads().held_objects_whole_table() {
        bump(&mut counts, o);
    }
    for &id in &ids {
        let mut held = Vec::new();
        let peer = w
            .objs
            .with_obj(id, |obj| {
                obj.held(&mut |r| held.push(r));
                obj.peer()
            })
            .flatten();
        if let Some(p) = peer {
            if !w.objs.is_alive(p) {
                // (a peer end that has been destroyed is forgotten by the survivor: it must not still be named)
                return Err(format!("{id:?} names a dead peer {p:?}"));
            }
            if w.objs.with_obj(p, |x| x.peer()).flatten() != Some(id) {
                return Err(format!(
                    "{id:?} names the peer {p:?}, which does not name it back"
                ));
            }
        }
        for h in held {
            bump(&mut counts, h);
        }
    }
    for (id, n) in &counts {
        let refs = w.objs.refs(*id).unwrap_or(0);
        if refs != *n {
            return Err(format!(
                "{id:?}: reference count {refs}, but {n} handles and live objects name it"
            ));
        }
    }
    // the ledger: a job's usage is exactly what live objects charged to it or below hold (LGS3: a destroyed object's credit is made at once, so
    // nothing is owed)
    let mut charged: Vec<(JobId, usize)> = Vec::new();
    let mut jobs = vec![JobId::ROOT, w.job];
    for &id in &ids {
        if let Some(Some(j)) = w.objs.with_obj(id, |o| match o {
            KObj::Job(j) => Some(j.id),
            _ => None,
        }) {
            jobs.push(j);
        }
        if let Some(j) = w.objs.job_of(id) {
            let bytes = w.objs.charged_bytes(id).unwrap_or(0);
            charged.push((j, bytes));
            jobs.push(j);
        }
    }
    jobs.sort_by_key(|j| format!("{j:?}"));
    jobs.dedup();
    for j in jobs {
        let below = |c: &&(JobId, usize)| w.jobs.is_within(c.0, j);
        let held = charged.iter().filter(below).count() as u64;
        let bytes = charged
            .iter()
            .filter(below)
            .map(|c| c.1 as u64)
            .sum::<u64>();
        let u = w.jobs.usage(j);
        let (used, used_bytes) = u.map_or((0, 0), |u| {
            (u.get(Resource::Objects), u.get(Resource::IpcBytes))
        });
        if used != held {
            return Err(format!("job {j:?}: the ledger says {used} objects, {held} are alive and charged to it or below"));
        }
        if used_bytes != bytes {
            return Err(format!(
                "job {j:?}: the ledger says {used_bytes} queued bytes, the objects hold {bytes}"
            ));
        }
    }
    Ok(())
}

/// The page-table frames of the user half of the world's address space (Sv39: the root, and every table below an entry that is valid and has no
/// read, write or execute bit), found by reading the tables as the hardware would.
pub fn table_frames(w: &World) -> usize {
    fn below(w: &World, table: Pfn, level: u32, user_half_only: bool) -> usize {
        let mut n = 1;
        let entries = if user_half_only { 256 } else { 512 };
        for i in 0..entries {
            let pte = w.mm.mem.read_u64((table << 12) + i * 8);
            let valid = pte & 1 != 0;
            let leaf = pte & 0b1110 != 0;
            if valid && !leaf && level > 0 {
                n += below(w, pte >> 10, level - 1, false);
            }
        }
        n
    }
    below(w, w.aspace.table().root(), 2, true)
}

/// T176 (4): at the end of a sequence every allocated frame is accounted for: the two page-table roots (the kernel's, which has nothing below it here,
/// and the space's, with the tables under its user half) and the pages the VMOs still hold.
pub fn frame_accounting(w: &World) -> Result<(), String> {
    let allocated = w.mm.db.total() - w.mm.db.free_count();
    let tables = 1 + table_frames(w) + w.extra_frames;
    let pages = w.vmos.frames_held() as usize;
    if allocated != tables + pages {
        return Err(format!(
            "{allocated} frames are allocated, but the page tables hold {tables} and the VMOs {pages}"
        ));
    }
    Ok(())
}

/// After every handle is closed and the sweep has run, nothing may be left.
pub fn baseline(w: &mut World) -> Result<(), String> {
    w.handles.drain(&mut w.objs.cx());
    cleanup(w);
    w.objs.cx().sweep(&[]);
    cleanup(w);
    if w.objs.live() != 0 {
        return Err(format!(
            "{} objects alive after every handle was closed and the sweep ran",
            w.objs.live()
        ));
    }
    for r in [Resource::Objects, Resource::IpcBytes] {
        let used = w.jobs.usage(JobId::ROOT).map_or(0, |u| u.get(r));
        if used != 0 {
            return Err(format!(
                "the root job still holds {used} of {r:?} after everything was closed"
            ));
        }
    }
    if w.objs.meter() != 0 {
        return Err(format!(
            "the object meter reads {} after everything was closed",
            w.objs.meter()
        ));
    }
    frame_accounting(w)
}

/// A handle in `table` carrying `rights` to job `job`'s one object (JBO1: a job has one object, and every handle names it): the object is made the first
/// time, taking a use of the job's record, and for a job below the root counted in its parent's `direct` (as `job_create`'s admission counts it, so its
/// destruction's count down balances); after that, a new handle to the same object.
#[allow(dead_code)]
pub fn job_handle_in(
    objs: &mut Kobjs,
    table: &mut HandleTable,
    jobs: &mut kcore::job::Jobs,
    job: JobId,
    rights: Rights,
) -> u64 {
    if jobs.heads().obj(job).is_some() {
        return ipc::job_handle_to(objs, table, jobs.heads(), job, rights)
            .unwrap()
            .0;
    }
    if let Some(parent) = jobs.heads().parent(job) {
        ipc::job_direct_up(objs, jobs.heads(), parent).unwrap();
    }
    jobs.retain(job);
    ipc::job_object_create(
        objs,
        table,
        job,
        rights,
        &mut ipc::Quota::new(jobs, kcore::job::Payer::unpoliced(JobId::ROOT)),
    )
    .unwrap()
    .0
}

/// A memory accessor over the host's `Single` that writes byte 1 to page `page` of VMO `id` (as another hart's `vmo_write`, a fault or a `vmo_commit` does) the first time
/// a section is ended after `skip` ends were let go by: the window a SNAPSHOT leaves between its prepare and its attach (`vmo_create_child` makes the child's object with the
/// section ended; NR4: the source gains an entry of its own there).
pub struct Writing<'a> {
    pub inner: kcore::vmofam::Single<'a, FakeMem>,
    pub id: kcore::aspace::VmoRef,
    pub page: u64,
    pub armed: bool,
    pub skip: u32,
}

impl<'a> Writing<'a> {
    pub fn new(
        mm: &'a mut Mm<FakeMem>,
        vmos: &'a mut Vmos,
        jobs: &'a mut kcore::job::Jobs,
        id: kcore::aspace::VmoRef,
        page: u64,
    ) -> Writing<'a> {
        Writing {
            inner: kcore::vmofam::Single::new(mm, vmos, jobs),
            id,
            page,
            armed: true,
            skip: 0,
        }
    }
}

impl kcore::vmofam::MemAccess<FakeMem> for Writing<'_> {
    fn hold_nodes(&mut self) -> &mut dyn kcore::hold::HoldNodes {
        self.inner.hold_nodes()
    }
    fn fam_keyed(
        &mut self,
        id: kcore::aspace::VmoRef,
        key: u64,
    ) -> kcore::vmofam::Sec<'_, FakeMem> {
        self.inner.fam_keyed(id, key)
    }
    fn family_of(&mut self, id: kcore::aspace::VmoRef) -> kcore::vmofam::Sec<'_, FakeMem> {
        self.inner.family_of(id)
    }
    fn uids(&mut self, n: u64) -> Result<u64, Status> {
        self.inner.uids(n)
    }
    fn fresh(&mut self) -> Result<kcore::vmofam::Sec<'_, FakeMem>, Status> {
        self.inner.fresh()
    }
    fn jobs(&mut self) -> &kcore::job::Jobs {
        self.inner.jobs()
    }
    fn ledger(&mut self) -> &mut dyn kcore::job::JobsAt {
        self.inner.ledger()
    }
    fn end(&mut self) {
        self.inner.end();
        if self.skip > 0 {
            self.skip -= 1;
        } else if self.armed {
            self.armed = false;
            let page = self.page;
            let f = self.inner.fam(self.id);
            f.vmos
                .write(f.mm, f.jobs, self.id.id, page * 4096, &[1])
                .expect("the source is written");
            self.inner.end();
        }
    }
    fn mm(&mut self) -> &mut Mm<FakeMem> {
        self.inner.mm()
    }
    fn jobs_mm(&mut self) -> (&mut dyn kcore::job::JobsAt, &mut Mm<FakeMem>) {
        self.inner.jobs_mm()
    }
    fn transit(&mut self, delta: i64) {
        self.inner.transit(delta)
    }
    fn notices(&mut self) -> Option<kcore::vmofam::Sec<'_, FakeMem>> {
        self.inner.notices()
    }
    fn reclaimable(&mut self) -> Option<kcore::vmofam::Sec<'_, FakeMem>> {
        self.inner.reclaimable()
    }
    fn swappable(&mut self) -> Option<kcore::vmofam::Sec<'_, FakeMem>> {
        self.inner.swappable()
    }
}

/// A memory accessor over the host's `Single` that releases VMO `id` (its last reference: the VMO is gone) the first time a section is ended: the window a
/// call leaves between its handle lookup and the store's work, in which another hart's `handle_close` of the last handle can take the VMO (`vmo_read`,
/// `vmo_write`: the user copy is a section of its own; `vmo_create_child`: the child's object is made with the section ended).
pub struct Releasing<'a> {
    pub inner: kcore::vmofam::Single<'a, FakeMem>,
    pub id: kcore::aspace::VmoRef,
    pub armed: bool,
    /// Section ends to let go by before the release.
    pub skip: u32,
}

impl<'a> Releasing<'a> {
    pub fn new(
        mm: &'a mut Mm<FakeMem>,
        vmos: &'a mut Vmos,
        jobs: &'a mut kcore::job::Jobs,
        id: kcore::aspace::VmoRef,
    ) -> Releasing<'a> {
        Releasing {
            inner: kcore::vmofam::Single::new(mm, vmos, jobs),
            id,
            armed: true,
            skip: 0,
        }
    }
}

impl kcore::vmofam::MemAccess<FakeMem> for Releasing<'_> {
    fn hold_nodes(&mut self) -> &mut dyn kcore::hold::HoldNodes {
        self.inner.hold_nodes()
    }
    fn fam_keyed(
        &mut self,
        id: kcore::aspace::VmoRef,
        key: u64,
    ) -> kcore::vmofam::Sec<'_, FakeMem> {
        self.inner.fam_keyed(id, key)
    }
    fn family_of(&mut self, id: kcore::aspace::VmoRef) -> kcore::vmofam::Sec<'_, FakeMem> {
        self.inner.family_of(id)
    }
    fn uids(&mut self, n: u64) -> Result<u64, Status> {
        self.inner.uids(n)
    }
    fn fresh(&mut self) -> Result<kcore::vmofam::Sec<'_, FakeMem>, Status> {
        self.inner.fresh()
    }
    fn jobs(&mut self) -> &kcore::job::Jobs {
        self.inner.jobs()
    }
    fn ledger(&mut self) -> &mut dyn kcore::job::JobsAt {
        self.inner.ledger()
    }
    fn end(&mut self) {
        self.inner.end();
        if self.skip > 0 {
            self.skip -= 1;
        } else if self.armed {
            self.armed = false;
            let f = self.inner.fam(self.id);
            f.vmos
                .release(f.mm, f.jobs, self.id.id)
                .expect("it was live");
            self.inner.end();
        }
    }
    fn mm(&mut self) -> &mut Mm<FakeMem> {
        self.inner.mm()
    }
    fn jobs_mm(&mut self) -> (&mut dyn kcore::job::JobsAt, &mut Mm<FakeMem>) {
        self.inner.jobs_mm()
    }
    fn transit(&mut self, delta: i64) {
        self.inner.transit(delta)
    }
    fn notices(&mut self) -> Option<kcore::vmofam::Sec<'_, FakeMem>> {
        self.inner.notices()
    }
    fn reclaimable(&mut self) -> Option<kcore::vmofam::Sec<'_, FakeMem>> {
        self.inner.reclaimable()
    }
    fn swappable(&mut self) -> Option<kcore::vmofam::Sec<'_, FakeMem>> {
        self.inner.swappable()
    }
}

/// The section of the family of the VMO `id` of a family store, found by its tag and checked against the uid it holds now (a host test that made the VMO
/// through the store's own `create` knows its id, not its `VmoRef`).
pub fn fam_by_id<M: kcore::pagetable::PhysMem>(
    acc: &mut dyn kcore::vmofam::MemAccess<M>,
    id: u64,
) -> kcore::vmofam::Sec<'_, M> {
    let r = {
        let f = acc.family_of(kcore::aspace::VmoRef { id, uid: 0 });
        f.vmos.vr(id)
    };
    acc.fam(r)
}
