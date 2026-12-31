//! T254 (OD195 (1), OD153 Q3): a thread's and a process's records are charged no less than the kernel heap they hold, as the kernel's
//! allocator gives it (each block at its size class or its run of frames, `kcore::job::charged_bytes`). A counting global allocator adds up the
//! blocks the code under test holds (the fake machine's own are left out, `common::EXEMPT`); each test builds many records through the
//! syscall layer and compares what they hold with the kernel bytes their job was charged, less the frames (stacks and tables, which are kernel
//! bytes too but are not heap: `Jobs::charge_frames`).
//!
//! * A thread (`THREAD_RECORD_BYTES`): what `thread_spawn` and the registration build here, the scheduler's record of it (`Sched2::spawn_on`,
//!   the same pure core the kernel runs), and the kernel crate's own entry, which the host cannot build and which holds the thread's node in the donation
//!   graph (TTB2: `DonateNode`, with its lock, inside the entry; `KERNEL_THREAD_BYTES`, held to the kernel's types by a compile-time assertion in
//!   `kernel/src/thread.rs`).
//! * A process (`PROCESS_RECORD_BYTES`): what `process_create` builds, and the first region of its space (the map of regions' first chunk and
//!   spare are the process's: `REGION_RECORD_BYTES` pays only for an entry's share).
//!
//! Each constant is mutation-checked: one size class lower fails here.
use kcore::aspace::{AddressSpace, Vmos};
use kcore::frame::FrameDb;
use kcore::ipc::{self, Quota};
use kcore::job::{
    charged_bytes, JobId, Jobs, Resource, KERNEL_THREAD_BYTES, PROCESS_RECORD_BYTES,
    THREAD_RECORD_BYTES,
};
use kcore::pagetable::{PageTable, Perms};
use kcore::Mm;
use ksys::{Process, UserState};
use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;
use std::sync::atomic::Ordering;
use std::sync::Mutex;

mod common;
use common::{FakeMem, EXEMPT};

// The heap held now by the code under test, each block as the kernel's allocator would charge it.
thread_local! {
    // (per thread: what the harness and other tests allocate on their own threads meanwhile is not counted)
    static HELD: Cell<i64> = const { Cell::new(0) };
}

/// Add `d` to this thread's count (nothing while the thread is being torn down).
fn add(d: i64) {
    let _ = HELD.try_with(|h| h.set(h.get() + d));
}
/// One measurement at a time (`common::EXEMPT` is the thread's own).
static ONE: Mutex<()> = Mutex::new(());

struct Counting;

fn counts() -> bool {
    EXEMPT.load(Ordering::Relaxed) == 0
}

// SAFETY: every call is passed to the system allocator unchanged; the counter is the thread's own cell.
unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, l: Layout) -> *mut u8 {
        if counts() {
            add(charged_bytes(l.size() as u64) as i64);
        }
        System.alloc(l)
    }
    unsafe fn dealloc(&self, p: *mut u8, l: Layout) {
        if counts() {
            add(-(charged_bytes(l.size() as u64) as i64));
        }
        System.dealloc(p, l)
    }
    unsafe fn realloc(&self, p: *mut u8, l: Layout, new: usize) -> *mut u8 {
        if counts() {
            add(charged_bytes(new as u64) as i64 - charged_bytes(l.size() as u64) as i64);
        }
        System.realloc(p, l, new)
    }
}

#[global_allocator]
static ALLOC: Counting = Counting;

fn held() -> i64 {
    HELD.with(Cell::get)
}

/// What the root job has been charged in kernel bytes that are heap: its kernel bytes less its kernel frames.
fn heap_charged(jobs: &Jobs) -> i64 {
    jobs.usage(JobId::ROOT).unwrap().get(Resource::KernelBytes) as i64
        - (jobs.kernel_frames() * 4096) as i64
}

const CODE: u64 = 0x40_0000;
const REC: u64 = 0x50_0000;

fn process(mm: &mut Mm<FakeMem>, kernel: &PageTable, job: JobId) -> Process {
    ksys::Process::new(
        ksys::ProcParts {
            aspace: std::sync::Arc::new(klock::aslock::AsCell::new(
                1,
                AddressSpace::new(PageTable::new_with_kernel_half(mm, kernel).unwrap()),
            )),
            handles: kcore::fbox::FBox::try_new(klock::htcell::HtCell::standalone(0, 4096))
                .expect("a handle table"),
            job,
            obj: None,
            detached: false,
            clock: 0,
        },
        ksys::ProcInner {
            ..Default::default()
        },
    )
    .started_with(
        kcore::asid::AsTag { asid: 1, gen: 1 },
        ksys::ProcState::Running,
    )
}

fn mm() -> Mm<FakeMem> {
    Mm {
        db: FrameDb::new(3000, 20000),
        mem: FakeMem::default(),
    }
}

/// Threads spawned into a process, registered, scheduled and entered in the donation graph: what they hold, with the kernel crate's entry
/// for each, is at most what their job was charged for them beyond their stacks.
#[test]
fn a_threads_record_pays_for_what_it_holds() {
    use kcore::sched2::{FixedPrio, SchedAttr};
    use kcore::sched_smp::Sched2;
    let _one = ONE.lock().unwrap_or_else(|e| e.into_inner());
    let mut mm = mm();
    let kernel = PageTable::new(&mut mm).unwrap();
    let mut us = UserState::new();
    us.fill_as_pool(600);
    ksys::put_process(&us.shared.procs, 1, process(&mut mm, &kernel, JobId::ROOT));
    ksys::put_process(&us.shared.procs, 2, process(&mut mm, &kernel, JobId::ROOT));
    let mut vmos = Vmos::new();
    let mut jobs = Jobs::new();
    let code = vmos.create(&mut jobs, 1).id;
    {
        let p2 = us.shared.procs.get(&2).unwrap();
        let s = p2.aspace.held_mut();
        s.set_meter(JobId::ROOT);
        s.reserve_regions(&mut jobs, 2).unwrap();
        let vr_5599 = vmos.vr(code);
        s.map_region(&mut vmos, CODE, 1, vr_5599, 0, Perms::RX.user())
            .unwrap();
    }
    let rec = vmos.create(&mut jobs, 1).id;
    let vr_5844 = vmos.vr(rec);
    us.shared
        .procs
        .get(&1)
        .unwrap()
        .aspace
        .held_mut()
        .map_region(&mut vmos, REC, 1, vr_5844, 0, Perms::RW.user())
        .unwrap();
    let p = us.shared.procs.get(&1).unwrap();
    let (h, _) = ipc::process_object_create_in(
        &mut kcore::ipc::Kobjs::new(&us.shared.reg, &mut us.sec),
        p.handles.held_mut(),
        2,
        false,
        &mut Quota::new(&mut jobs, kcore::job::Payer::unpoliced(JobId::ROOT)),
    )
    .unwrap();
    let bytes: Vec<u8> = [CODE, 7, 0x1234, 0, 0, 0, 0, 0]
        .iter()
        .flat_map(|v: &u64| v.to_le_bytes())
        .collect();
    kcore::usercopy::copy_to_user(
        us.shared.procs.get(&1).unwrap().aspace.held_mut(),
        &mut mm,
        &mut vmos,
        &mut jobs,
        REC,
        &bytes,
    )
    .unwrap();
    let sched = Sched2::new(2, FixedPrio::new);
    let attr = SchedAttr {
        prio: 10,
        rr: false,
    };
    let mut tid = 1000;
    // (the first round warms the tables every kernel has from boot: the scheduler's and the process's first chunks; it
    // is not measured)
    for (n, measured) in [
        (2u64, false),
        (1, true),
        (2, true),
        (4, true),
        (8, true),
        (16, true),
        (32, true),
        (64, true),
    ] {
        let (h0, c0) = (held(), heap_charged(&jobs));
        for _ in 0..n {
            let mut s = ksys::thread_spawn_sections(
                &mut us,
                &mut kcore::vmofam::Single::new(&mut mm, &mut vmos, &mut jobs),
                1,
                10,
                [h.0, REC, 56, 0, 0, 0],
            )
            .unwrap();
            tid += 1;
            ksys::thread_registered_by_spawner(&mut us, tid, &mut s);
            // (pinned: the worst case of the run queue's index, `PrioQueues::pinned` and `pins`, T339)
            let t = sched.spawn_on(0, attr, Some(0)).unwrap();
            let _ = t;
        }
        // (the handle table's growth is settled after the call, as the kernel does: charged to the job that holds it)
        us.shared
            .procs
            .get(&1)
            .unwrap()
            .handles
            .held_mut()
            .settle_growth(|b| jobs.charge(JobId::ROOT, Resource::KernelBytes, b).is_ok());
        let heap = held() - h0 + (n * KERNEL_THREAD_BYTES) as i64;
        // (less the sections, HR2: none is held here, and their charge is `kcore/tests/section_size.rs`'s to hold against its own heap)
        let paid = heap_charged(&jobs) - c0 - (n * kcore::job::THREAD_SECTION_BYTES) as i64;
        if !measured {
            continue;
        }
        println!(
            "{n} threads: heap {heap}, charged {paid} ({} each)",
            heap / n as i64
        );
        assert!(
            heap <= paid,
            "{n} threads hold {heap} heap bytes (with the kernel's own entry, KERNEL_THREAD_BYTES {KERNEL_THREAD_BYTES}) and are charged {paid} beyond their stacks (THREAD_RECORD_BYTES {THREAD_RECORD_BYTES})"
        );
    }
}

/// Processes made by `process_create`, each with its first region: what they hold is at most what their job was charged for them beyond
/// their root tables. (At most 32 at a time: the backstop on processes in one job.)
#[test]
fn a_processs_record_pays_for_what_it_holds() {
    let _one = ONE.lock().unwrap_or_else(|e| e.into_inner());
    let mut mm = mm();
    let kernel = PageTable::new(&mut mm).unwrap();
    let mut us = UserState::new();
    us.fill_as_pool(600);
    let mut jobs = Jobs::new();
    let mut vmos = Vmos::new();
    ksys::put_process(&us.shared.procs, 1, process(&mut mm, &kernel, JobId::ROOT));
    // (a process's id is its object's koid: the processes made below get koids, which must not meet the id this world gave process 1 by hand)
    us.reg.fast_forward_koid(1000);
    let code = vmos.create(&mut jobs, 1).id;
    // (the first round warms the process table and the pools every kernel has from boot; it is not measured)
    for (n, measured) in [
        (1u64, false),
        (1, true),
        (2, true),
        (4, true),
        (8, true),
        (16, true),
    ] {
        let (h0, c0) = (held(), heap_charged(&jobs));
        for _ in 0..n {
            ksys::process_create(
                &mut us,
                &mut mm,
                &mut jobs,
                &kernel,
                true,
                1,
                abi::user::STACK_ARENA_BASE,
                [0; 6],
            )
            .unwrap();
            let pid = us.procs.keys().max().unwrap();
            let s = us.shared.procs.get(&pid).unwrap().aspace.held_mut();
            s.reserve_regions(&mut jobs, 1).unwrap();
            let vr_10273 = vmos.vr(code);
            s.map_region(&mut vmos, CODE, 1, vr_10273, 0, Perms::RX.user())
                .unwrap();
        }
        us.shared
            .procs
            .get(&1)
            .unwrap()
            .handles
            .held_mut()
            .settle_growth(|b| jobs.charge(JobId::ROOT, Resource::KernelBytes, b).is_ok());
        let heap = held() - h0;
        let paid = heap_charged(&jobs) - c0;
        if !measured {
            continue;
        }
        println!(
            "{n} processes: heap {heap}, charged {paid} ({} each)",
            heap / n as i64
        );
        assert!(
            heap <= paid,
            "{n} processes hold {heap} heap bytes and are charged {paid} beyond their tables (PROCESS_RECORD_BYTES {PROCESS_RECORD_BYTES})"
        );
    }
}
