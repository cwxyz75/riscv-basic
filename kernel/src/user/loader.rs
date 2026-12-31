//! The program loader: `start` (S3b).

use super::call::{call_end, CallCx};
use super::*;

/// Load `image` into a new process and start it with start argument `arg`. Returns the
/// process id and the id of its thread. It takes the locks of what it touches, each where it touches it: the memory locks, the objects and the kernel's
/// table through a call with no process (`CallCx::kernel`), the process's `PROC` over its first thread's registration. A kernel thread's work at boot (and
/// the self-tests'), never a user thread's. The whole of it runs with interrupts off, as a user's call does (the lookups pin an epoch, and the frame
/// ledger's audit must not see the process half built).
pub fn start(image: &[u8], arg: u64) -> Result<(u64, Tid), LoadError> {
    let mut cx = CallCx::kernel().map_err(|_| LoadError::NoMemory)?;
    // Interrupts off for the whole construction (MLK1, K5): until the process is in the table its page tables are in no term of the frame ledger, and the
    // ledger's audit stops a hart at the first instant its interrupts are on.
    #[cfg(not(feature = "fault-loader-irq-on"))]
    let started = crate::irq::off(|| build_and_start(&mut cx, image, arg));
    // (the negative control, `make os-ktest-loader-neg`: interrupts on while the test audits, as before the fix)
    #[cfg(feature = "fault-loader-irq-on")]
    let started = if crate::user_tests::AUDITING.load(core::sync::atomic::Ordering::Acquire) {
        build_and_start(&mut cx, image, arg)
    } else {
        crate::irq::off(|| build_and_start(&mut cx, image, arg))
    };
    crate::irq::off(|| call_end(cx));
    // (a deferred-work worker kicked while the program was built has its wake owed until now, when no lock is held)
    crate::deferred::kick_owed();
    started
}

#[allow(
    clippy::arithmetic_side_effects,
    clippy::expect_used,
    clippy::indexing_slicing
)]
// INVARIANT: boot-time process start: the segments were checked by `elf::parse` (offsets and sizes inside the file, addresses in the user half); a pid is a u64 counter that never wraps (a start at its end is refused)
#[allow(clippy::large_stack_frames)] // KT13: boot or test only, on a stack nothing else is under (the boot thread's start of `init`, or an SMP test's program)
fn build_and_start(cx: &mut CallCx, image: &[u8], arg: u64) -> Result<(u64, Tid), LoadError> {
    if image.is_empty() {
        return Err(LoadError::NoProgram);
    }
    let parsed = elf::parse(image).map_err(|e| match e {
        elf::ElfError::NoMemory => LoadError::NoMemory,
        e => LoadError::Elf(e),
    })?;
    // (AC1b: a program runs only on the ABI it was built for, and one with no note was not built by this tree's rules; nothing is allocated yet)
    if !elf::abi_fits(image, (abi::version::MAJOR, abi::version::MINOR)) {
        return Err(LoadError::Abi);
    }
    if !kmem::kernel_half_unchanged() {
        return Err(LoadError::KernelHalfChanged);
    }
    // (the copies of a static-PIE's segments its relocations are applied to are made before any memory lock is taken: a segment is larger
    // than the heap's headroom, and an allocation inside the ledger's gate cannot charge what it lacks itself, T271 PR B, OD227; a refusal is NO_MEMORY)
    let mut copies: Vec<Option<Vec<u8>>> = Vec::new();
    copies
        .try_reserve_exact(parsed.segments.len())
        .map_err(|_| LoadError::NoMemory)?;
    for seg in &parsed.segments {
        copies.push(if parsed.pie && !parsed.relocs.is_empty() {
            let bytes = &image[seg.offset as usize..(seg.offset + seg.filesz) as usize];
            let mut copy = Vec::new();
            crate::heap::transient(|| copy.try_reserve_exact(bytes.len()))
                .map_err(|_| LoadError::NoMemory)?;
            copy.extend_from_slice(bytes);
            Some(copy)
        } else {
            None
        });
    }
    let mut copies = copies.iter_mut().map(Option::as_mut);
    loader_point(); // (nothing is built yet: an ask made here is pending, or taken, for the whole build)
    let shared = super::shared();
    let mut mem = crate::vmofam::Session::call();
    super::syslib::ensure(&mut mem);
    let table = PageTable::new_with_kernel_half(mem.mm(), &kmem::kernel_table())
        .ok_or(LoadError::NoMemory)?;
    let mut aspace = AddressSpace::new(table);
    aspace.set_meter(JobId::ROOT); // (T297: its regions' records and tables are charged, to the root job)
    let mut vmo_ids: Vec<kcore::aspace::VmoRef> = Vec::new();
    // HD2: a static-PIE is placed at a random base in the mapping arena (the span reserved by the first fit among random tries), its stack at a random
    // place in the stack arena (a guard page below and above), and its relocations applied to the copy of each segment before it is mapped. An `ET_EXEC` image
    // goes where it was linked, its stack below `STACK_TOP`.
    let mut base = 0u64;
    let mut stack_top = STACK_TOP;
    let mut lib = ksys::LibRange::default();
    let built = (|| -> Result<(), LoadError> {
        let mut random = |n: u64| crate::entropy::placement_below(n);
        if parsed.pie {
            base = ksys::place_anywhere(&mut random, &aspace, parsed.span, None)
                .ok_or(LoadError::NoMemory)?;
            let total = (STACK_RESERVE_PAGES + 2) * 4096;
            let slots =
                (abi::user::STACK_ARENA_END - abi::user::STACK_ARENA_BASE - total) / 4096 + 1;
            let at = abi::user::STACK_ARENA_BASE + random(slots) * 4096;
            stack_top = at + 4096 + STACK_RESERVE_PAGES * 4096;
        }
        for seg in &parsed.segments {
            let (first, end) = seg.pages();
            let (first, end) = (first + base / 4096, end + base / 4096);
            let bytes = match copies.next().flatten() {
                Some(copy) => {
                    parsed.relocate(seg, copy, base);
                    &copy[..]
                }
                None => &image[seg.offset as usize..(seg.offset + seg.filesz) as usize],
            };
            // (each segment a family of its own, T305 B)
            let uid = mem.uids(1).map_err(|_| LoadError::NoMemory)?;
            let k = mem.fresh().map_err(|_| LoadError::NoMemory)?;
            k.vmos.reserve_one().map_err(|_| LoadError::NoMemory)?; // (KT9: the slot's room first)
            let id = k
                .vmos
                .create_in(k.jobs, end - first, JobId::ROOT, uid)
                .map_err(|_| LoadError::NoMemory)?;
            vmo_ids.push(id);
            k.vmos
                .write(k.mm, k.jobs, id.id, seg.vaddr % 4096, bytes)
                .map_err(|_| LoadError::NoMemory)?;
            // (the page tables are built and charged to the root job as `process_map` does it, exactly: T297)
            aspace
                .reserve_regions(k.jobs, 1)
                .map_err(|_| LoadError::NoMemory)?;
            aspace
                .reserve_tables(k.mm, k.jobs, JobId::ROOT, first * 4096, end - first)
                .map_err(|_| LoadError::NoMemory)?;
            aspace
                .map_region(
                    k.vmos,
                    first * 4096,
                    end - first,
                    id,
                    0,
                    parsed.mapped_perms(seg),
                )
                .map_err(|_| LoadError::NoMemory)?;
        }
        let uid = mem.uids(1).map_err(|_| LoadError::NoMemory)?;
        let k = mem.fresh().map_err(|_| LoadError::NoMemory)?;
        k.vmos.reserve_one().map_err(|_| LoadError::NoMemory)?; // (KT9: the slot's room first)
                                                                // (KLIM4, OD407 (4): the main stack is 8 MiB reserved, a RESERVE VMO of which the top `STACK_COMMIT_INITIAL` pages are committed (and charged) now, and
                                                                // mapped grow-down: a fault below them commits 16 pages at a time. Its page tables are built for the whole reservation here, as for any mapping:
                                                                // a fault builds none)
        let stack = k
            .vmos
            .create_with(k.jobs, STACK_RESERVE_PAGES, JobId::ROOT, true, uid)
            .map_err(|_| LoadError::NoMemory)?;
        vmo_ids.push(stack);
        k.vmos
            .commit(
                k.mm,
                k.jobs,
                stack.id,
                STACK_RESERVE_PAGES - abi::user::STACK_COMMIT_INITIAL,
                abi::user::STACK_COMMIT_INITIAL,
            )
            .map_err(|_| LoadError::NoMemory)?;
        let stack_lo = stack_top - STACK_RESERVE_PAGES * 4096;
        aspace
            .reserve_regions(k.jobs, 1)
            .map_err(|_| LoadError::NoMemory)?;
        aspace
            .reserve_tables(k.mm, k.jobs, JobId::ROOT, stack_lo, STACK_RESERVE_PAGES)
            .map_err(|_| LoadError::NoMemory)?;
        aspace
            .map_region(
                k.vmos,
                stack_lo,
                STACK_RESERVE_PAGES,
                stack,
                0,
                Perms::RW.user(),
            )
            .map_err(|_| LoadError::NoMemory)?;
        if !aspace.set_growsdown(k.vmos, stack_lo) {
            return Err(LoadError::NoMemory);
        }
        // AB7: the system library, at a random place of its own
        let (range, _span) = super::syslib::map_into(&mut mem, JobId::ROOT, &mut aspace)
            .map_err(|_| LoadError::NoMemory)?;
        lib = range;
        Ok(())
    })();
    // (OD158 (5): the process has a real process object, and its id is that object's koid. Nobody holds a handle to it: the kernel's own table
    // does, so that the object lives, and is reachable for the sweep, as long as the process does; the teardown lets it go. At the end of the koids
    // (CNT1) or at the process backstop no process is started)
    // (the memory section ends first, and the object's charge enters the ledger's gate around itself alone: OBJ comes before the ledger's gate, OSP4 part 2)
    kcore::vmofam::MemAccess::end(&mut mem);
    loader_point();
    let (hold, clock) = crate::irq::off(|| {
        let counted = built.is_ok() && shared.reserve_process();
        let hold = counted
            .then(|| {
                ipc::process_object_create_own_in(
                    &mut cx.objs(),
                    &mut shared.ktable.lock(),
                    false,
                    &mut ipc::Quota::new(
                        &mut crate::kmem::lazy_jobs(),
                        kcore::job::Payer::unpoliced(JobId::ROOT),
                    ),
                )
                .ok()
            })
            .flatten();
        if counted && hold.is_none() {
            // (the unit taken for it, if any, goes back: the object was not made)
            shared.release_process();
        }
        // (OF2: the process's CPU clock, shared by its object and its threads)
        let clock = shared
            .clocks
            .alloc()
            .expect("a CPU clock record for the first process");
        if let Some((handle, obj, _)) = hold {
            ipc::process_set_kernel_hold(&mut cx.objs(), obj, handle);
            ipc::process_set_clock(&mut cx.objs(), obj, clock);
        }
        (hold, clock)
    });
    let tag = shared.asids.alloc();
    // (KLIM8: a process holds a cell of the pool from its creation, as `process_create`'s do: the cell's index is its slot in the tables of the processes on their way out)
    let pooled = shared.as_pool.take();
    let built = built.and_then(|()| {
        hold.zip(pooled.as_ref())
            .map(|_| ())
            .ok_or(LoadError::NoMemory)
    });
    let pid = hold.map_or(0, |(_, _, pid)| pid);
    // (T207 PR 3d: the lists of mappings name processes: the space's owner id is the process id)
    aspace.set_owner_in(&mut mem, pid);
    if let Err(e) = built {
        shared.clocks.free(clock);
        // (the tables it was charged for go with it)
        mem.jobs().credit_frames(JobId::ROOT, aspace.table_pages());
        aspace.destroy_user_in(&mut mem);
        for id in vmo_ids {
            let f = mem.fam(id);
            let _ = f.vmos.release(f.mm, f.jobs, id.id);
        }
        if let Some(cell) = pooled {
            shared.as_pool.give(cell);
        }
        if hold.is_some() {
            shared.release_process();
        }
        return Err(e);
    }
    #[allow(clippy::expect_used)] // INVARIANT: `built` was an error without a cell
    let mut cell = pooled.expect("a pooled cell for the first process");
    #[allow(clippy::panic)] // INVARIANT: the pool gives a cell no one else holds
    if klock::aslock::AsCell::arm(&mut cell, pid, aspace).is_err() {
        panic!("a cell the pool gave is shared");
    }
    // (boot: running out of memory here is a failure to start)
    let handles = kcore::fbox::FBox::try_new(klock::htcell::HtCell::new(
        pid,
        MAX_HANDLES,
        cell.handle_growth().clone(),
        cell.handle_dir().clone(),
    ))
    .expect("memory for the first process's handle table");
    let process = Process::new(
        ksys::ProcParts {
            aspace: cell,
            handles,
            job: JobId::ROOT,
            obj: hold.map(|(_, obj, _)| obj),
            detached: false,
            clock,
        },
        ksys::ProcInner {
            vmos: vmo_ids,
            stack_hint: super::calls::random_stack_hint(),
            ..Default::default()
        },
    )
    .started_with(tag, ProcState::Running);
    process.set_start(base + parsed.entry, arg, lib);
    // Every process starts with one handle, value 1: the bootstrap channel (SYSCALLS.md).
    let mut process = process;
    // (as the process object's: the section ends, and the ledger's gate is held around each charge alone)
    kcore::vmofam::MemAccess::end(&mut mem);
    let made = crate::irq::off(|| bootstrap_channel(cx, &mut process, shared.first_handle_gen));
    if !made {
        shared.clocks.free(clock);
        shared.release_process();
        let vmos = core::mem::take(&mut process.lock().vmos);
        let aspace = klock::aslock::AsCell::take(process.aspace);
        mem.jobs().credit_frames(JobId::ROOT, aspace.table_pages());
        aspace.destroy_user_in(&mut mem);
        for id in vmos {
            let f = mem.fam(id);
            let _ = f.vmos.release(f.mm, f.jobs, id.id);
        }
        return Err(LoadError::NoMemory);
    }
    // (the thread's stack comes from the same locks)
    // (the root job has no limits: these charges only keep its usage honest)
    let jobs = mem.jobs();
    let _ = jobs.charge(JobId::ROOT, Resource::Processes, 1);
    let _ = jobs.charge(
        JobId::ROOT,
        Resource::KernelBytes,
        kcore::job::PROCESS_RECORD_BYTES,
    );
    // (the table's root, a frame of kernel memory: its tables were charged as they were built)
    // (the root job has no limits, so only the boot commit could refuse these, on a machine with almost no RAM: it would leave init's stack
    // and table uncharged and the credits at its end would not balance, so the boot stops there, saying why)
    let charged = jobs.charge_frames(JobId::ROOT, 1).is_ok()
        && charge_thread(&mut &*jobs, kcore::job::Payer::unpoliced(JobId::ROOT)).is_ok();
    assert!(
        charged,
        "boot: the commit has no room for the first process's root table and kernel stack"
    );
    // (the memory locks are let go before the spawn: a kernel stack comes from the frames, and the objects' locks come before them)
    drop(mem);
    loader_point();
    // (the root job's index of its processes, which `put_process` below puts in the table, under the root job's lock with no memory lock held
    // (LGS3: `JOB` comes before `FRAME`): boot, so no room is a failure to start, T335 F)
    let jobs = crate::kmem::ledger();
    assert!(
        jobs.reserve_member(JobId::ROOT).is_ok(),
        "boot: no memory for the root job's index of its processes"
    );
    jobs.add_member(JobId::ROOT, pid);
    let tid = crate::irq::off(|| spawn_first(cx, pid, process, stack_top, lib.base));
    Ok((pid, tid))
}

/// A point of the build with no lock held, where the boot test of the frame ledger asks for an audit (`user_tests::loader_point`).
fn loader_point() {
    #[cfg(any(not(feature = "release"), feature = "release-suite"))]
    crate::user_tests::loader_point();
}

/// Make the new process's bootstrap channel: the kernel keeps one end, the other is the process's handle 1, the first insert of its own table. `false`: no
/// memory for the channel; the kernel's hold on the process object is let go (the process will not start).
#[allow(clippy::expect_used)] // INVARIANT: a fresh handle transfers, and an empty table has room
#[allow(clippy::large_stack_frames)]
// KT13: boot or test only, on a stack nothing else is under (the boot thread's start of `init`, or an SMP test's program)
#[inline(never)]
fn bootstrap_channel(cx: &mut CallCx, process: &mut Process, first_gen: u64) -> bool {
    let kt_cell = ktable();
    let Ok((kernel_end, process_end)) = ipc::channel_create_in(
        &mut cx.objs(),
        &mut kt_cell.lock(),
        &mut ipc::Quota::new(
            &mut crate::kmem::lazy_jobs(),
            kcore::job::Payer::unpoliced(JobId::ROOT),
        ),
    ) else {
        // (the process will not start: the kernel's hold on its object goes, and the object with it)
        if let Some(obj) = process.obj() {
            if let Some(h) = ipc::process_take_kernel_hold(&mut cx.objs(), obj) {
                let _ = kt_cell.lock().close(&mut cx.objs(), h);
            }
        }
        return false;
    };
    // (the process's end has the kernel's own end as its peer: `object_signal_peer` on it is NOT_SUPPORTED)
    let _ = ipc::channel_mark_kernel_peer(&mut cx.objs(), &*kt_cell.lock(), process_end);
    // (the kernel's table stays locked across the move: the collector's root step cannot pass between the removal and the insert; the removal shades the object, SW1)
    let mut kt = kt_cell.lock();
    let entry = kt
        .remove_for_transfer(&mut cx.objs(), process_end)
        .expect("a fresh handle can be transferred");
    // (the table is the process's own, a local no one else can reach yet: no lock)
    process.lock().kernel_end = Some(kernel_end);
    let table = process.handles.owned_table();
    let first = table
        .insert(&mut cx.objs(), entry.obj, entry.rights)
        .expect("an empty table has room");
    drop(kt);
    assert_eq!(
        first,
        abi::BOOTSTRAP_HANDLE,
        "the bootstrap channel must be handle 1"
    );
    // (AB3, test builds: the generations the later handles start at; the bootstrap handle above is value 1 by the ABI)
    table.set_first_generation(first_gen);
    true
}

/// The process goes in the table and its first thread is spawned (user threads may run on any hart; kernel threads stay on the boot hart by default) and
/// registered, as `thread_spawn` does: under the process's `PROC`, which the new thread's first act takes, so it does nothing before it is in its
/// process's set and has its room. Boot: running out of memory here is a failure to start.
#[allow(clippy::expect_used, clippy::indexing_slicing)] // INVARIANT: boot: no memory is a failure to start; the image has more than 11 words
#[allow(clippy::large_stack_frames)]
// KT13: boot or test only, on a stack nothing else is under (the boot thread's start of `init`, or an SMP test's program)
#[inline(never)]
fn spawn_first(cx: &mut CallCx, pid: u64, process: Process, stack_top: u64, lib_base: u64) -> Tid {
    let shared = super::shared();
    let (entry, arg) = (process.entry(), process.arg());
    let clock = process.clock;
    // (JBO1: the process counts in the root job's `direct`; the kernel's permanent reference keeps the root's object for the structure reference)
    debug_assert!(
        kmem::job_heads().obj(JobId::ROOT).is_some(),
        "the root job's object is made in `fresh_state`"
    );
    kcore::ipc::job_direct_up(&mut cx.objs(), kmem::job_heads(), JobId::ROOT)
        .expect("the root job's object is the kernel's for good");
    ksys::put_process(&shared.procs, pid, process);
    // (the root job has a process now: its object's NO_PROCESSES falls, T308)
    kcore::ipc::sync_job_signals(&mut cx.objs(), &mut kmem::lazy_jobs(), JobId::ROOT);
    let room = shared
        .reserve_part()
        .expect("memory for the first thread's record");
    assert!(
        shared.reserve_thread_slot(),
        "boot: the thread backstop has no room for the first thread"
    );
    let mut image = kcore::fbox::FBox::try_new(ksys::initial_general(entry, stack_top, arg, 0, 0))
        .expect("memory for the first thread's registers");
    image[11] = lib_base; // (`a2`: the system library's base, AB7)
    let mut spawn = ksys::Spawn {
        first: None,
        handle: 0,
        prio: 10,
        suspended: false,
        pid,
        obj: None,
        stack: None,
        rr: false,
        spawned: false,
        image: Some(image),
        room: Some(room),
        exc_room: None, // (nothing covers a process the boot loader makes)
    };
    let mut part = spawn.take_part();
    // (T388: the first thread's register-state records, as `spawn_prepared` puts in a spawned thread's: made here, before the process's lock is taken, as the
    // image is; boot, so no room is a failure to start)
    if let Some(p) = part.as_deref_mut() {
        let spares = crate::fp::make_spares();
        assert!(
            spares.is_some(),
            "boot: no memory for the first thread's register state"
        );
        if let Some(spares) = spares {
            p.set_spares(spares.fp, spares.vec);
        }
    }
    // (WN2: and what its waits need, as `prepare_user_thread` makes for a spawned thread)
    let wait = thread::prepare_wait_state();
    #[allow(clippy::expect_used)] // INVARIANT: boot: no memory is a failure to start
    let wait = wait.expect("memory for the first thread's wait record and section");
    // (the record is looked at in an epoch read section with interrupts off, as `with_process`; nothing else can end a process with no thread and no handle)
    with_process(pid, |p| {
        let mut g = p.lock();
        g.reserve_thread()
            .expect("memory for the first thread's place in its process");
        let tid = thread::spawn_boot_clocked(
            kcore::kwindow::BootKthread::FirstUser,
            "user",
            10,
            user_thread_main,
            0,
            clock,
            (part, wait),
        );
        shared.clocks.thread_started(clock);
        ksys::thread_registered_locked(
            &mut ksys::ProcCx {
                shared,
                sec: cx.sec(),
            },
            tid,
            &mut spawn,
            Some((p, &mut g)),
        );
        tid
    })
    .expect("the first process")
}
