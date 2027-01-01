//! Kernel-side tests of user mode (S3b): the boot-time user suite (`init`) is run as a real
//! process and must exit cleanly; processes that misbehave on purpose (`crash`) must be
//! ended with the right exit code while the kernel carries on; and tearing a process down
//! must give back every frame and every kernel object (INVARIANTS H6).

use crate::{kmem, thread, user};
use abi::status::Status;
use alloc::format;
use alloc::string::String;
use core::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use kcore::sched2::MS;

use crate::report::Outcome;

/// The exit code of a process ended by a fault is `-1000 - kind` (SYSCALLS.md, "User address space and process start";
/// `abi::arch::fault`): every page fault is one kind, whatever the access.
use abi::arch::fault::{exit_code, ILLEGAL, PAGE_FAULT};

/// Free frames, plus the device directory's (IOMMU6): the first domain of a device id grows the directory for good (its device stays
/// quarantined after the domain goes), which is the kernel's structure, not a leak.
fn free_frames() -> usize {
    crate::irq::off(kmem::free_frames_accounted) + crate::iommu::directory_frames()
}

/// The four terms of `free_frames_accounted`, for a leak report: (the leaf's free frames, per-hart caches, kernel stacks, heap); the first, second
/// and fourth read under one take of the heap's lock (a slab's frame moves between a cache and the heap only under it, T271).
fn frame_terms() -> (usize, usize, usize, usize) {
    let (free, cached, heap) = crate::irq::off(|| {
        let mut f = kmem::frame_ops();
        crate::heap::locked(|h| (f.mm().db.free_count(), kmem::cached_frames(), h.frames_held))
    });
    (free, cached, crate::kstack::frames_held(), heap)
}

/// What else a frame leak report says (T227): the per-hart frame-cache fill, the heap's charged headroom, what it drew from the class-N
/// reserve and its inline slab refills and refusals (T271: the heap has no frame pool and no window, so no frame is ever in hand between it
/// and a cache or the leaf), the kernel stacks in use, the threads that have exited and still hold a stack, the FP and vector state records,
/// and the walk oracle of the stack window ([`windows_walked`]). Read after the terms, so a moving count is seen as such.
fn frame_extras() -> String {
    let fill: alloc::vec::Vec<usize> = (0..crate::smp::started().max(1))
        .map(|i| crate::percpu::hart(i).frame_cache.mirror())
        .collect();
    let stacks = windows_walked();
    format!(
        "per-hart frame caches {fill:?}, heap headroom {} and drawn {:?} (slab frames taken inline, small refusals: {:?}), kernel stacks live {}, \
         exited threads not reaped {}, FP and vector records {}; walked and formula: stack window {stacks:?}",
        crate::heap::headroom(),
        crate::heap::drawn(),
        crate::heap::inline_stats(),
        crate::kstack::LIVE.load(core::sync::atomic::Ordering::Relaxed),
        thread::exited_unreaped(),
        crate::fp::entry_count(),
    )
}

/// T227's walk oracle: `(walked, formula)` for the kernel-stack window, with interrupts off (`kstack::frames_walked`). (The heap had a window
/// of its own until T271 PR B; its frames are slabs and runs now, counted by the heap.)
pub fn windows_walked() -> (usize, usize) {
    crate::irq::off(crate::kstack::frames_walked)
}

/// The walk oracle as a check: the stack window holds exactly what its formula says (the leak oracle counts the formula, so a frame a path
/// leaves in the window uncounted would read as a leak, or hide one).
pub fn windows_hold_what_their_formulas_say() -> Outcome {
    let stacks = windows_walked();
    if stacks.0 == stacks.1 {
        Ok(())
    } else {
        Err(format!("walked and formula: stack window {stacks:?}"))
    }
}

/// Set while the auditors live: the negative-control kernel (`fault-loader-irq-on`) loads with interrupts on only then, so that its boot reaches the test.
#[cfg(feature = "fault-loader-irq-on")]
pub(crate) static AUDITING: AtomicBool = AtomicBool::new(false);
/// An auditing thread of `audit_while_the_loader_builds`: its id (0: none), and whether an audit is asked of it.
struct Auditor {
    tid: AtomicU64,
    wanted: AtomicBool,
}
/// The auditor on the loader's hart ([`NEAR`]), and, where there is more than one hart, one on another ([`FAR`]).
static AUDITORS: [Auditor; 2] = [const {
    Auditor {
        tid: AtomicU64::new(0),
        wanted: AtomicBool::new(false),
    }
}; 2];
const NEAR: usize = 0;
const FAR: usize = 1;
static AUDIT_STOP: AtomicBool = AtomicBool::new(false);
/// The points of the loader reached while the auditors lived; the near auditor's audits made and those that got no reading; and the audits of
/// either that found an identity broken.
static LOADER_POINTS: AtomicU64 = AtomicU64::new(0);
static AUDITS_MADE: AtomicU64 = AtomicU64::new(0);
static AUDITS_UNREAD: AtomicU64 = AtomicU64::new(0);
static AUDITS_BROKEN: AtomicU64 = AtomicU64::new(0);

/// A point of the boot loader (`user::loader`: before it builds, and twice where the new process's tables are built and it is not in the table): ask
/// each auditor for one audit.
///
/// The near auditor runs above the loader **on the loader's hart**. Where interrupts are on, the wake switches to it here and now; where they are off,
/// as they must be, the switch stays pending until the loader reaches a preempt point, which must be after the process is in the table. So what it
/// finds depends on the loader alone, never on a timer or the machine's speed, and the pass or fail of the check rests on it.
///
/// The far auditor's stop lands at whatever instant the loader's hart next has interrupts on: by chance, so it only adds to what can be caught (a
/// stretch with interrupts on that has no preempt point), and a broken reading of its own is all it reports. One audit an ask: it cannot starve
/// the loader.
pub(crate) fn loader_point() {
    if AUDITORS[NEAR].tid.load(Ordering::Acquire) == 0 {
        return;
    }
    LOADER_POINTS.fetch_add(1, Ordering::Relaxed);
    for a in [&AUDITORS[FAR], &AUDITORS[NEAR]] {
        let tid = a.tid.load(Ordering::Acquire);
        if tid != 0 {
            a.wanted.store(true, Ordering::Release);
            thread::wake(tid);
        }
    }
}

/// Audit the books once each time the loader's points ask, until told to end. `which`: [`NEAR`] or [`FAR`].
fn auditor(which: usize) {
    let wanted = &AUDITORS[which].wanted;
    loop {
        // (prepared before the look, so a wake between the two is not lost)
        let _ = thread::wait_prepared(
            || wanted.load(Ordering::Acquire) || AUDIT_STOP.load(Ordering::Acquire),
            || thread::Registered::Yes,
            u64::MAX,
        );
        if !wanted.swap(false, Ordering::AcqRel) {
            if AUDIT_STOP.load(Ordering::Acquire) {
                return;
            }
            continue;
        }
        // (4: no still reading within the audit's own bound, which says nothing about the books)
        let r = crate::ledger::audit();
        if r.is_err() && r != Err(4) {
            AUDITS_BROKEN.fetch_add(1, Ordering::Relaxed);
        }
        if which == NEAR {
            if r == Err(4) {
                AUDITS_UNREAD.fetch_add(1, Ordering::Relaxed);
            } else {
                AUDITS_MADE.fetch_add(1, Ordering::Relaxed);
            }
        }
    }
}

/// The books are exact wherever an audit can stop the boot loader (MLK1: a reading stops a hart, and preempts its thread, only where its interrupts are
/// on): a new process's page tables are no term of the books until the process is in the table, so the loader is never stopped between. The loader's own
/// points ask for the audits (`loader_point`), so the check needs no timing.
fn audit_while_the_loader_builds() -> Outcome {
    // (the near auditor's hart is this thread's, which the boot thread does not leave)
    let here = crate::irq::off(|| crate::percpu::this().index.load(Ordering::Relaxed));
    #[cfg(feature = "fault-loader-irq-on")]
    AUDITING.store(true, Ordering::Release);
    let spawn = |which: usize, hart: usize| {
        let tid = thread::spawn_on("auditor", crate::MAIN_PRIO + 1, auditor, which, hart);
        AUDITORS[which].tid.store(tid, Ordering::Release);
        tid
    };
    let near = spawn(NEAR, here);
    let far = (crate::smp::started() > 1).then(|| spawn(FAR, usize::from(here == 0)));
    let ran = load_twenty_programs();
    for a in &AUDITORS {
        a.tid.store(0, Ordering::Release);
    }
    AUDIT_STOP.store(true, Ordering::Release);
    for tid in [Some(near), far].into_iter().flatten() {
        thread::wake(tid);
        thread::join(tid);
    }
    ran?;
    audits_found_the_books_exact()
}

/// The loader's work under the auditor. A frame of its own (KT13).
#[inline(never)]
fn load_twenty_programs() -> Outcome {
    for _ in 0..20 {
        match run(user::CRASH_ELF, 8) {
            Ok(42) => {}
            r => return Err(format!("the program: {r:?}")),
        }
    }
    Ok(())
}

/// What the auditor counted, after it ended. A frame of its own (KT13).
#[inline(never)]
fn audits_found_the_books_exact() -> Outcome {
    let (points, made, broken, unread) = (
        LOADER_POINTS.load(Ordering::Relaxed),
        AUDITS_MADE.load(Ordering::Relaxed),
        AUDITS_BROKEN.load(Ordering::Relaxed),
        AUDITS_UNREAD.load(Ordering::Relaxed),
    );
    if broken != 0 {
        return Err(format!(
            "{broken} audits found the books broken ({made} made on the loader's hart)"
        ));
    }
    if unread != 0 {
        return Err(format!("{unread} audits got no still reading"));
    }
    // (three points a program, and at least the one audit that follows each program's)
    if points != 60 || made < 20 {
        return Err(format!("{points} points of the loader and {made} audits"));
    }
    Ok(())
}

fn run(image: &[u8], arg: u64) -> Result<i32, String> {
    let (pid, tid) =
        user::start(image, arg).map_err(|e| format!("could not start the program: {e:?}"))?;
    Ok(user::finish(pid, tid))
}

/// How long a failed `no_process_or_vmo_survives_init` goes on watching the survivors before it says what is left (T278: slow or stuck),
/// in ticks (milliseconds), and the timeout of the wait after init for the teardowns of what init left (T308: a wait on their event, woken
/// by each teardown's last credit; the timeout only says a teardown is stuck, it is not what the check rests on). Spent only on a failure.
const LEAK_RESAMPLE_TICKS: u64 = 5000;

/// How long the teardowns of the processes left when init ends may take before the boot prints where each one is (T265: about 0.23 s for
/// some fifty at four harts on a quiet host, 0.3 s before the teardowns shared their sweeps). A diagnostic threshold, not a verdict.
const SETTLE_BUDGET_TICKS: u64 = 1000;

/// The kernel's end of init's bootstrap channel, for the helper thread.
static mut HELPER_END: Option<user::KernelEnd> = None;

/// A stand-in server on the kernel side of init's bootstrap channel (see the comment in
/// suite.rs above `wait_arguments_are_checked`): the first 4 bytes of a request are a
/// transaction id, the 5th the operation.
#[allow(clippy::large_stack_frames)] // KT13: boot or test only, on a stack nothing else is under
fn helper_main(_: usize) {
    // SAFETY: set by `run_all` just before this thread is spawned, taken once here.
    let end =
        unsafe { (*core::ptr::addr_of_mut!(HELPER_END)).take() }.expect("the helper's end was set");
    let mut last: i32 = 0;
    loop {
        if !end.wait_readable(u64::MAX) {
            continue;
        }
        // (a `channel_call`'s request has a reply id, and is answered by it, CALL2; a plain message is answered by a plain write, as the launcher tests'
        // requests are)
        match end.read_request() {
            Ok((msg, id)) if msg.len() >= 5 => match msg[4] {
                b'E' => {
                    last = end
                        .reply_handles(id, &msg, &[])
                        .err()
                        .map_or(0, |e| e.code());
                }
                b'D' => {
                    thread::sleep_ns(3 * MS);
                    last = end
                        .reply_handles(id, &msg, &[])
                        .err()
                        .map_or(0, |e| e.code());
                }
                b'L' => {
                    // (a reply far later than the shortest deadline a test gives: a host that stalls the guest for a few milliseconds does not make it come first)
                    thread::sleep_ns(40 * MS);
                    last = end
                        .reply_handles(id, &msg, &[])
                        .err()
                        .map_or(0, |e| e.code());
                }
                b'N' => {
                    let _ = end.write(&[0xad, 0xde, 0, 0, b'n']);
                    let _ = end.reply_handles(id, &msg, &[]);
                }
                b'R' => {
                    // the status of the last 'D' or 'L' reply (CALL2: CALLER_GONE when its call had ended), in the bytes after the request's own five
                    let mut m = msg[..5].to_vec();
                    m.extend_from_slice(&last.to_le_bytes());
                    let _ = end.reply_handles(id, &m, &[]);
                }
                b'C' => break,
                b'I' => {
                    // hand over the `crash` program image as a VMO (for the user-level launcher)
                    let _ = end.reply_with_vmo(id, &msg[..5], user::CRASH_ELF);
                }
                b'B' => {
                    // the boot image as a read-only VMO (for the launcher tests)
                    if let Ok(h) = user::ktable_readonly_vmo(user::BOOT_IMAGE) {
                        if end.reply_handles(id, &msg[..5], &[h]).is_err() {
                            user::ktable_close(h);
                        }
                    }
                }
                b'A' => {
                    // the conformance program image (AB9)
                    let _ = end.reply_with_vmo(id, &msg[..5], user::ABI_CONFORMANCE_ELF);
                }
                b'F' => {
                    // the guest fuzzer's program image (KT8)
                    let _ = end.reply_with_vmo(id, &msg[..5], user::KFUZZ_ELF);
                }
                b'H' => {
                    // the `hello` program image, for the runtime tests
                    let _ = end.reply_with_vmo(id, &msg[..5], user::HELLO_ELF);
                }
                b'T' => {
                    thread::sleep_ns(3 * MS);
                    break;
                }
                _ => {} // 'S' and anything else: silence
            },
            Ok(_) => {}
            Err(Status::ShouldWait) => {}
            Err(_) => break, // PEER_CLOSED: the process is gone
        }
    }
    end.close();
}

/// L13, acceptance: an idle hart takes no timer interrupt over a second: there is no tick, and nothing is armed on it. Hart 1 is idle while this thread sleeps
/// on hart 0.
fn idle_harts_take_no_timer_ticks() -> Outcome {
    use crate::smp;
    if smp::started() < 2 {
        return Ok(());
    }
    thread::sleep_ns(20 * MS); // let the previous test's work on hart 1 drain
    let ticks0 = crate::percpu::hart(1)
        .timer_ticks
        .load(core::sync::atomic::Ordering::Relaxed);
    thread::sleep_ns(1000 * MS);
    let ticks = crate::percpu::hart(1)
        .timer_ticks
        .load(core::sync::atomic::Ordering::Relaxed)
        - ticks0;
    if ticks > 2 {
        return Err(format!(
            "idle hart 1 took {ticks} timer interrupts in a second: it should take none"
        ));
    }
    Ok(())
}

pub use crate::report::Report;

#[allow(clippy::large_stack_frames)] // KT13: boot or test only, on a stack nothing else is under
pub fn run_all() -> Report {
    let mut tests: alloc::vec::Vec<(String, Outcome)> = alloc::vec::Vec::new();
    let mut push = |name: &str, r: Outcome| tests.push((String::from(name), r));

    push(
        "user_programs_are_embedded",
        if user::SUITE_ELF.len() > 1000 && user::CRASH_ELF.len() > 1000 {
            Ok(())
        } else {
            Err(String::from(
                "the user programs were not built before the kernel (run `make os-user`)",
            ))
        },
    );

    push(
        "idle_harts_take_no_timer_ticks",
        idle_harts_take_no_timer_ticks(),
    );

    // (the system library's two VMOs are made at the first program start and kept for good: built before the baselines, so that they are not counted as
    // init's leak on a boot whose earlier tests started no program, the release content's)
    user::build_system_library();
    // The user-level suite, as a process.
    let frames = free_frames();
    let frames_terms = frame_terms();
    let frames_extras = frame_extras();
    let vmos_before = crate::irq::off(|| crate::vmofam::vmo_count() as usize);
    let threads_before = thread::thread_count();
    let tids_before = thread::tids();
    // (T278: whether a failing leak check below has printed the leak report already)
    let mut leak_reported = false;
    let code = (|| -> Result<i32, String> {
        // (AC1: the suite is handed the root job, the root resource and a debug resource as the first message on its bootstrap channel, before the
        // helper protocol's 5-byte messages begin; it reads them once at its start and duplicates them on demand)
        let (pid, tid, end) = user::start_with_roots(
            user::SUITE_ELF,
            u64::from(cfg!(feature = "sched-round-robin")),
        )
        .map_err(|e| format!("could not start init: {e:?}"))?;
        // SAFETY: the helper thread has not been spawned yet; it takes this once.
        unsafe { *core::ptr::addr_of_mut!(HELPER_END) = Some(end) };
        let helper = thread::spawn("helper", 20, helper_main, 0);
        let code = user::finish(pid, tid);
        thread::join(helper);
        Ok(code)
    })();
    // A child that outlived init dies asynchronously (kill flag, then its own exit): give it a
    // bounded time, so one leaking test does not also fail the leak checks below.
    // (T265, T278: init's end kills every child it left, some fifty at four harts, and their teardowns run at once; that took about 0.3 s
    // on a quiet host and longer on a loaded one, past the 0.2 s this wait had, which failed the checks below on processes that were only
    // slow. The wait is now for every process to be gone from the table and from the record of those on their way out, up to the 5 s of
    // the leak watch: a stuck teardown still fails, a slow one does not, and how long it took is printed for every boot as one `leak:
    // settle` line, with how many processes there were and how many sweeps ran meanwhile.)
    let (t0, left, sweeps0) = (thread::ticks(), user::process_count(), user::sweep_epoch());
    // (what the wait reads is the ledger: a process counts against the root job until its teardown's last step credits it; the record of
    // those on their way out is a diagnostic, printed when the storm is slow)
    // (T308: woken by each teardown's last credit, which is the event the ledger reading waits for; not a poll)
    let _ = user::wait_for_teardowns(
        || user::process_count() == 0 && user::job_ledger().1 == 0,
        thread::now_ns().saturating_add(LEAK_RESAMPLE_TICKS.saturating_mul(MS)),
    );
    // (KSC6, OD297: what the last teardowns left unreachable is the collector's, and it runs when it is asked and a hart is free: wait, bounded, for it to have
    // run, so the checks below see the objects its pass frees; a collector that never runs fails them, which is the point of them)
    // (and what teardowns left to the workers, which run below this thread: the device worker credits a revoked vector's charge to its job only after
    // its fence and its harts' retires, `iommu::device_outstanding`; until then the job and its parents are still held, by a release on its way)
    let owed = || crate::deferred::any_pending() || crate::iommu::device_outstanding();
    let owed_at_end = owed();
    // (work goes both ways, a worker's to the collector too: each idle reading is taken twice, so a handoff between the two reads of one is seen)
    let idle = || !user::collector::busy() && !owed();
    for _ in 0..LEAK_RESAMPLE_TICKS {
        if idle() && idle() {
            break;
        }
        thread::sleep_ns(MS);
    }
    let took = thread::ticks().wrapping_sub(t0);
    if took > SETTLE_BUDGET_TICKS {
        // (slower than a few times what a quiet host takes: say where each process is, so a slow stage names itself before any check fails)
        user::report_processes();
    }
    let _ = core::fmt::Write::write_fmt(
        &mut crate::console::Console,
        format_args!(
            "leak: settle {took} ms: {left} processes in the table when init ended, {} charged to the root job now, {} sweeps begun meanwhile, deferred work owed {owed_at_end} when the teardowns ended and {} now\n",
            user::job_ledger().1,
            user::sweep_epoch().wrapping_sub(sweeps0),
            owed()
        ),
    );
    let reported = user::reported();
    push(
        "init_runs_in_user_mode_and_passes",
        match &code {
            Ok(0) if reported.0 > 0 && reported.1 == 0 => Ok(()),
            Ok(c) => Err(format!(
                "init exit code {c}, {} user tests passed, {} failed",
                reported.0, reported.1
            )),
            Err(e) => Err(e.clone()),
        },
    );
    // (frames in flight settle: a dead thread's stack goes back as its hart switches away, a heap service moves frames between the terms; a leak does not
    // settle, so the check waits a bounded time for the count to come back before it fails; T227)
    // (T207, OMM4: a dying VMO's pages go back on the memory worker; the check drains what is left itself, so that it waits for no thread)
    for _ in 0..200 {
        crate::vmofam::drain_all_now();
        if free_frames() == frames {
            break;
        }
        thread::sleep_ns(MS);
    }
    push(
        "process_teardown_returns_every_frame",
        if free_frames() == frames {
            Ok(())
        } else {
            let pending = kcore::aspace::DRAIN_PENDING.load(core::sync::atomic::Ordering::Acquire);
            let at = free_frames();
            crate::vmofam::drain_all_now();
            let terms = frame_terms();
            Err(format!(
                "free frames {} -> {} (database, caches, stacks, heap: {:?} -> {:?}; a dying VMO still to drain: {pending}; after one more drain: {}; \
                 before init: {frames_extras}; now: {})",
                frames,
                at,
                frames_terms,
                terms,
                free_frames(),
                frame_extras()
            ))
        },
    );
    push(
        "kernel_windows_hold_what_their_formulas_say_after_init",
        windows_hold_what_their_formulas_say(),
    );
    // (read once, where the check reads it: what a failing check prints is what it saw, not what is left by the time the report is made)
    let (pager_parts, pager_text) = user::pager_leftover_parts();
    let owed_then = (
        crate::deferred::any_pending(),
        crate::iommu::device_outstanding(),
        user::collector::busy(),
    );
    push(
        "no_process_or_vmo_survives_init",
        if user::process_count() == 0
            && user::futex_sleepers() == 0
            && pager_parts == (0, 0, 0)
            && crate::fp::entry_count() == 0 // (the enabled records; a thread's spare records are fields of its part, freed with it, and a leaked part is `user::process_count` above and the ledger below)
            && crate::irq::off(|| crate::vmofam::vmo_count() as usize) == vmos_before
            && user::job_ledger() == (1, 0, 0, 0, 0, 0)
            // (IOMMU6) no device domain, no I/O-mapped page and no leaked mapping record is left
            && (159..=161).all(|w| crate::iommu::stat(w) == 0)
            // (IOMMU7) no live vector and none leaked
            && crate::aia::stat(146) == 0
            && crate::aia::stat(149) == 0
        {
            Ok(())
        } else {
            // (T278: the survivors name themselves, and each thread says where it waits, before the summary)
            user::report_processes();
            thread::report_threads(&tids_before);
            leak_reported = true;
            let summary = format!(
                "{} processes and {} VMOs left (wanted 0 and {vmos_before}), {} futex sleepers, {} pager waiters or pagers (waiting threads, live pager objects, pager table entries: {:?}); (jobs, \
                 processes, threads) {:?}, wanted (1, 0, 0, 0, 0, 0); device domains, I/O-mapped pages, leaked holds {:?}; vectors live and leaked {:?}; (workers' items, device work, collector) owed when read {:?}",
                user::process_count(),
                crate::irq::off(|| crate::vmofam::vmo_count() as usize),
                user::futex_sleepers(),
                pager_parts.0 + pager_parts.1 + pager_parts.2,
                (pager_parts, &pager_text),
                user::job_ledger(),
                [159, 160, 161].map(crate::iommu::stat),
                [146, 149].map(crate::aia::stat),
                owed_then
            );
            // (T278: then wait a few seconds more and say what is left, so a teardown that is only slow is told from one that is stuck;
            // the check has failed already, on the counts above)
            let t0 = thread::ticks();
            let _ = user::wait_for_teardowns(
                || user::process_count() == 0 && user::dying::count() == 0,
                thread::now_ns().saturating_add(LEAK_RESAMPLE_TICKS.saturating_mul(MS)),
            );
            let _ = core::fmt::Write::write_fmt(
                &mut crate::console::Console,
                format_args!(
                    "leak: {} ms later: {} processes ({} on their way out), {} kernel threads, (jobs, processes, threads) {:?}, {} objects, {} free frames\n",
                    thread::ticks().wrapping_sub(t0),
                    user::process_count(),
                    user::dying::count(),
                    thread::thread_count(),
                    user::job_ledger(),
                    user::live_objects(),
                    free_frames()
                ),
            );
            Err(summary)
        },
    );
    thread::sleep_ns(3 * MS); // detached user threads and their stacks are freed as the hart switches away from them
    push(
        "no_kernel_thread_survives_init",
        if thread::thread_count() == threads_before {
            Ok(())
        } else {
            if !leak_reported {
                thread::report_threads(&tids_before);
            }
            Err(format!(
                "kernel threads {} -> {}",
                threads_before,
                thread::thread_count()
            ))
        },
    );
    // KT13: how deep the kernel stacks of the threads that ended went, against the budget (half a stack). The offender, if any,
    // is named, and the perturbation, fuzz and allocation-failure runs inherit the check.
    {
        let used = thread::stack_high_water();
        let _ = core::fmt::Write::write_fmt(
            &mut crate::console::Console,
            format_args!(
                "kernel: deepest kernel stack use among ended threads (the deliberate deep-stack test left out): {used} of {} bytes (budget {})\n",
                thread::STACK_BYTES,
                thread::STACK_BUDGET
            ),
        );
        // (how close the boot came to running out of memory, for the gate to show: the machine's commit, which jobs and the kernel share)
        let _ = core::fmt::Write::write_fmt(
            &mut crate::console::Console,
            format_args!(
                "kernel: lowest commit room {} of {} pages\n",
                crate::kmem::machine().lowest_room(),
                crate::kmem::machine().commit_limit()
            ),
        );
        push(
            "kernel_stack_budget",
            match thread::stack_budget_violation() {
                None => Ok(()),
                Some((name, tid, used)) => Err(format!(
                    "kernel thread {name} (tid {tid}) used {used} of its {} byte stack, over the {} byte budget",
                    thread::STACK_BYTES,
                    thread::STACK_BUDGET
                )),
            },
        );
    }
    push(
        "process_exit_releases_all_objects",
        if user::live_objects() == 0 {
            Ok(())
        } else {
            if !leak_reported {
                user::report_processes(); // (T278: the live objects by kind, and what holds them)
            }
            Err(format!(
                "{} kernel objects left alive after init exited",
                user::live_objects()
            ))
        },
    );
    // (ORG1, the leak oracle of the dying lists: every reference a destruction put on a list was paid and every shell was ended; a shell no list holds any
    // more is out of the live count and the ledger, so only this check sees it)
    push(
        "dying_lists_owe_nothing_after_init_exited",
        match user::dying_owed() {
            (0, 0) => Ok(()),
            (refs, shells) => Err(format!(
                "{refs} references owed and {shells} shells outstanding after init exited"
            )),
        },
    );
    // (T261 A5: the end-of-range counter boot stops here: the suite has taken the thread ids to their end, so no more user programs start;
    // the leak checks above are what it asks of the kernel after the counters ran out)
    #[cfg(not(feature = "release"))]
    if crate::dtb::boot_arg_present("shard=e") {
        return Report {
            tests,
            user_reported: reported,
        };
    }

    // Programs that misbehave: the kernel ends them and keeps running.
    let faults: [(u64, &str, i32); 8] = [
        (
            1,
            "user_store_to_kernel_memory_is_fatal",
            exit_code(PAGE_FAULT),
        ),
        (
            2,
            "user_load_from_kernel_memory_is_fatal",
            exit_code(PAGE_FAULT),
        ),
        (3, "user_store_to_own_text_is_fatal", exit_code(PAGE_FAULT)),
        (4, "user_jump_to_data_is_fatal", exit_code(PAGE_FAULT)),
        (
            5,
            "user_privileged_instruction_is_fatal",
            exit_code(ILLEGAL),
        ),
        (
            6,
            "user_jump_to_unmapped_memory_is_fatal",
            exit_code(PAGE_FAULT),
        ),
        (7, "user_null_pointer_load_is_fatal", exit_code(PAGE_FAULT)),
        (
            10,
            "user_jump_to_kernel_text_is_fatal",
            exit_code(PAGE_FAULT),
        ),
    ];
    for (arg, name, want) in faults {
        let frames = free_frames();
        let got = run(user::CRASH_ELF, arg);
        let leaked = frames.saturating_sub(free_frames());
        push(
            name,
            match got {
                Ok(c) if c == want && leaked == 0 => Ok(()),
                Ok(c) if c == want => Err(format!("ended correctly but leaked {leaked} frames")),
                Ok(c) => Err(format!("exit code {c}, want {want}")),
                Err(e) => Err(e),
            },
        );
    }
    push(
        "a_syscall_with_sp_in_the_kernel_is_harmless",
        match run(user::CRASH_ELF, 11) {
            Ok(7) => Ok(()),
            Ok(c) => Err(format!("exit code {c}, want 7")),
            Err(e) => Err(e),
        },
    );
    push(
        "the_stack_has_a_guard_page",
        match run(user::CRASH_ELF, 12) {
            Ok(c) if c == exit_code(PAGE_FAULT) => Ok(()),
            Ok(c) => Err(format!("exit code {c}, want a page fault")),
            Err(e) => Err(e),
        },
    );
    push(
        "kernel_top_level_slots_are_stable",
        if kmem::kernel_half_unchanged() {
            Ok(())
        } else {
            Err(String::from(
                "the kernel's top-level page-table slots changed after boot",
            ))
        },
    );
    // Two processes alive at once, each with a private marker at the same stack address.
    let frames = free_frames();
    let two = (|| -> Result<(), String> {
        let a = user::start(user::CRASH_ELF, 9 | (0x11 << 8)).map_err(|e| format!("{e:?}"))?;
        let b = user::start(user::CRASH_ELF, 9 | (0x22 << 8)).map_err(|e| format!("{e:?}"))?;
        let (ca, cb) = (user::finish(a.0, a.1), user::finish(b.0, b.1));
        if (ca, cb) == (0x11, 0x22) {
            Ok(())
        } else {
            Err(format!(
                "exit codes ({ca}, {cb}), want (17, 34): the processes saw each other's memory"
            ))
        }
    })();
    push("two_processes_do_not_share_memory", two);
    // The same, switching through the yield syscall.
    let yielding = (|| -> Result<(), String> {
        let a = user::start(user::CRASH_ELF, 13 | (0x33 << 8)).map_err(|e| format!("{e:?}"))?;
        let b = user::start(user::CRASH_ELF, 13 | (0x44 << 8)).map_err(|e| format!("{e:?}"))?;
        let (ca, cb) = (user::finish(a.0, a.1), user::finish(b.0, b.1));
        if (ca, cb) == (0x33, 0x44) {
            Ok(())
        } else {
            Err(format!("exit codes ({ca}, {cb}), want (51, 68)"))
        }
    })();
    push("yielding_processes_do_not_share_memory", yielding);
    push(
        "two_process_teardown_returns_every_frame",
        if free_frames() == frames {
            Ok(())
        } else {
            Err(format!("free frames {} -> {}", frames, free_frames()))
        },
    );
    push(
        "user_exit_code_is_reported",
        match run(user::CRASH_ELF, 8) {
            Ok(42) => Ok(()),
            Ok(c) => Err(format!("exit code {c}, want 42")),
            Err(e) => Err(e),
        },
    );
    // Bad programs are refused before anything is built.
    // (the header and what follows it, 16 KiB of the suite's image: the first byte is the ELF magic, which the loader checks before it reads any more, so the rest
    // of the copy proved nothing; the copy of the whole image was a 3 MB run, which the release content's boot, at the end of 700 tests, could not get and panicked)
    let mut corrupt = alloc::vec::Vec::from(&user::SUITE_ELF[..16 * 1024]);
    corrupt[0] = 0;
    let frames = free_frames();
    push(
        "a_corrupt_program_is_refused_without_leaks",
        match user::start(&corrupt, 0) {
            Err(user::LoadError::Elf(_)) if free_frames() == frames => Ok(()),
            Err(e) => Err(format!(
                "refused with {e:?}, free frames {} -> {}",
                frames,
                free_frames()
            )),
            Ok(_) => Err(String::from("a corrupt ELF was started")),
        },
    );
    // AC1b: a program built for another ABI, or with no note, is refused before anything is built: the note of a copy of `crash` is patched
    // (the major one up, the minor one above the kernel's, the note's type changed so that it is no longer the ABI note), and each is
    // `LoadError::Abi` with no frame left behind
    let note = abi::version::note(abi::version::MAJOR, abi::version::MINOR);
    let mut other_abi = String::new();
    for (what, at, bytes) in [
        (
            "major + 1",
            20usize,
            abi::version::MAJOR.wrapping_add(1).to_le_bytes(),
        ),
        (
            "major - 1",
            20,
            abi::version::MAJOR.wrapping_sub(1).to_le_bytes(),
        ),
        (
            "minor + 1",
            24,
            abi::version::MINOR.wrapping_add(1).to_le_bytes(),
        ),
        ("no note", 8, 0x7f7f_7f7fu32.to_le_bytes()),
    ] {
        let mut copy = crate::heap::transient(|| alloc::vec::Vec::from(user::CRASH_ELF));
        let Some(at_note) = copy.windows(note.len()).position(|w| w == note) else {
            other_abi = String::from("the crash program carries no note with this build's pair");
            break;
        };
        copy[at_note + at..at_note + at + 4].copy_from_slice(&bytes);
        let frames = free_frames();
        match user::start(&copy, 0) {
            Err(user::LoadError::Abi) if free_frames() == frames => {}
            Err(e) => {
                other_abi = format!(
                    "{what}: refused with {e:?}, free frames {frames} -> {}",
                    free_frames()
                );
                break;
            }
            Ok(_) => {
                other_abi = format!("{what}: a program built for another ABI was started");
                break;
            }
        }
    }
    push(
        "a_program_built_for_another_abi_is_not_started",
        if other_abi.is_empty() {
            Ok(())
        } else {
            Err(other_abi)
        },
    );
    push(
        "the_frame_ledger_is_exact_while_the_boot_loader_builds_a_program",
        audit_while_the_loader_builds(),
    );
    Report {
        tests,
        user_reported: reported,
    }
}
