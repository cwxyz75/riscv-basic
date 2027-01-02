//! The kernel timer object's side of the machine (OF1; OSP4): the per-hart queues under their `TIMERQ` locks, the hints the tick reads with no lock, the
//! two-step expiry the tick runs, and the move of a hart's timers when the hart goes offline. A timer's own state is its object's body (`kcore::timer::Timer`,
//! under its `OBJ`); its entry waits in its home hart's queue (`kcore::timer::HartQueue`, under that hart's `TIMERQ`). The tick takes **no `OBJ0`** to look
//! or to pop: its hart's `TIMERQ` alone, let go before any timer's `OBJ` is taken to raise its signal.

use super::*;
use kcore::wallclock::ClockChunk;

/// One hart's timer queue under its `TIMERQ` (class `Timerq`, instance = hart), seen by the order checker (`crate::lockcheck::Machine`): after a timer's `OBJ`,
/// before the ledger's gate (a timer's room in the queues is reserved before its charge, and its object taken after it: OSP4 part 2).
type KQueue = klock::Spin<kcore::timer::HartQueue, crate::lockcheck::Machine>;

/// One bucket of the CPU-clock timer list under its `CPUTIMERS` (class `Cputimers`, instance = bucket; K19): after a timer's `OBJ` and its hart's `TIMERQ`,
/// before `AS`; under it the scheduler's alarm (`TT`, `RQ`) is written. Never two held.
type KCpuBucket = klock::Spin<kcore::timer::CpuBucket, crate::lockcheck::Machine>;

/// The CPU list's buckets (K19), each empty until a timer promises a place in it (KLIM2).
struct KCpuLocks(alloc::boxed::Box<[KCpuBucket]>);

impl kcore::timer::CpuLocks for KCpuLocks {
    fn with(&self, bucket: usize, f: &mut dyn FnMut(&mut kcore::timer::CpuBucket)) {
        if let Some(l) = self.0.get(bucket) {
            let mut g = l.lock();
            f(&mut g);
        }
    }
}

/// The entries of one block of the clocks' chunk directory: 32 KiB, a run no larger than the stated order, whatever the backstop (OD227 point 7).
const DIR_BLOCK: usize = 4096;

/// A block of the directory.
type DirBlock = alloc::boxed::Box<[core::sync::atomic::AtomicPtr<ClockChunk>]>;

/// The machine's timer queues, one per started hart, and the chunks of the clocks' cells (CLK1, `kcore::wallclock`).
struct KQueues(alloc::boxed::Box<[KQueue]>, alloc::boxed::Box<[DirBlock]>);

impl KQueues {
    fn dir(&self, i: usize) -> Option<&core::sync::atomic::AtomicPtr<ClockChunk>> {
        self.1.get(i / DIR_BLOCK)?.get(i % DIR_BLOCK)
    }
}

impl kcore::timer::QueueLocks for KQueues {
    fn harts(&self) -> usize {
        self.0.len()
    }

    fn with(&self, hart: usize, f: &mut dyn FnMut(&mut kcore::timer::HartQueue)) {
        if let Some(q) = self.0.get(hart) {
            let mut g = q.lock();
            f(&mut g);
        }
    }

    fn clock_chunks(&self) -> usize {
        // (every block is full but the last)
        self.1.last().map_or(0, |last| {
            (self.1.len().saturating_sub(1))
                .saturating_mul(DIR_BLOCK)
                .saturating_add(last.len())
        })
    }

    fn clock_chunk(&self, i: usize) -> Option<&ClockChunk> {
        let p = self.dir(i)?.load(Ordering::Acquire);
        // SAFETY: null, or a chunk `clock_chunk_or_make` leaked into this slot, which is never changed or freed after it (the queues live for good).
        unsafe { p.as_ref() }
    }

    fn clock_chunk_or_make(&self, i: usize) -> Option<&ClockChunk> {
        if let Some(c) = self.clock_chunk(i) {
            return Some(c);
        }
        let slot = self.dir(i)?;
        let made = falloc::FBox::try_new(ClockChunk::try_new().ok()?).ok()?;
        let made = alloc::boxed::Box::into_raw(made.into_box());
        if slot
            .compare_exchange(
                core::ptr::null_mut(),
                made.cast::<ClockChunk>(),
                Ordering::AcqRel,
                Ordering::Acquire,
            )
            .is_err()
        {
            // SAFETY: `made` came from `Box::into_raw` above and was not published (another made the chunk first), so it is still this caller's alone.
            drop(unsafe { alloc::boxed::Box::from_raw(made) });
        }
        self.clock_chunk(i)
    }
}

/// The queues `init` made, kept for good (the registry holds the other share): what the tick and `program_timer` reach with no `OBJ0`. Null before.
static TIMER_QUEUES: core::sync::atomic::AtomicPtr<kcore::timer::Queues> =
    core::sync::atomic::AtomicPtr::new(core::ptr::null_mut());

/// The queues, or `None` before `init`.
fn queues() -> Option<&'static kcore::timer::Queues> {
    // SAFETY: the pointer is null or points into an `Arc` of which `init` leaked one share, so the queues are never freed or moved.
    unsafe { TIMER_QUEUES.load(Ordering::Acquire).as_ref() }
}

/// Give the registry the queues of every hart that was started, and the CPU clocks (boot, with the user state, after the secondaries are up).
#[allow(clippy::expect_used)] // INVARIANT: boot only, before any timer is made
pub(super) fn init(reg: &mut kcore::object::Registry<ipc::KObj>, objects: usize) {
    let harts = crate::smp::started().max(1);
    let locks: alloc::boxed::Box<[KQueue]> = (0..harts)
        .map(|h| {
            klock::Spin::new(
                klock::Class::Timerq,
                u32::try_from(h).unwrap_or(u32::MAX),
                kcore::timer::HartQueue::new(),
            )
        })
        .collect();
    let len = kcore::wallclock::chunks_for(objects);
    let chunks = (0..len)
        .step_by(DIR_BLOCK)
        .map(|at| {
            (at..len.min(at.saturating_add(DIR_BLOCK)))
                .map(|_| core::sync::atomic::AtomicPtr::new(core::ptr::null_mut()))
                .collect()
        })
        .collect();
    let qs = alloc::sync::Arc::new(kcore::timer::Queues::new(alloc::boxed::Box::new(KQueues(
        locks, chunks,
    ))));
    let buckets: alloc::boxed::Box<[KCpuBucket]> = (0..kcore::timer::CPU_BUCKETS)
        .map(|b| {
            klock::Spin::new(
                klock::Class::Cputimers,
                u32::try_from(b).unwrap_or(u32::MAX),
                kcore::timer::CpuBucket::new(),
            )
        })
        .collect();
    let cpu = alloc::sync::Arc::new(kcore::timer::CpuTimers::new(alloc::boxed::Box::new(
        KCpuLocks(buckets),
    )));
    // (OSP5: the hot calls' set shares the queues: a hot `timer_create` enters its timer, a hot close takes it out; K19: and the CPU list, which the timer
    // interrupt's CPU expiry reaches through it)
    super::hot::set_timer_queues(alloc::sync::Arc::clone(&qs), alloc::sync::Arc::clone(&cpu));
    reg.timers.set_cpu_timers(cpu);
    let kept = alloc::sync::Arc::clone(&qs);
    TIMER_QUEUES.store(
        alloc::sync::Arc::into_raw(kept).cast_mut(),
        Ordering::Release,
    );
    reg.timers
        .set_queues(qs)
        .expect("the timer queues, before any timer");
    reg.timers.set_cpu_source(crate::thread::cpu_source()); // (OF2)
}

/// Is a timer on `hart` due at `now`? Two loads, no lock; false before the user state exists.
pub fn due(hart: usize, now: u64) -> bool {
    super::USER_READY.load(Ordering::Acquire) && queues().is_some_and(|q| q.hints().due(hart, now))
}

/// The hard expiry of the first timer on `hart` (what its hardware timer must be armed for), or `None`. No lock.
pub fn next_hard(hart: usize) -> Option<u64> {
    queues().and_then(|q| q.hints().hard(hart))
}

/// Expire what is due on `hart` at `now` (the tick, trap context, interrupts off), at most one batch, in two steps: the hart's `TIMERQ` alone to pop what is
/// due (no `OBJ0`), let go; then each popped timer's `OBJ` to raise its signal if its arming is still the one popped (TM1), and its waiters woken after the
/// locks. What stays due is picked up by the next tick, which `program_timer` arms at once.
pub fn tick(hart: usize, now: u64) {
    let Some(qs) = queues() else { return };
    let mut popped = [None; kcore::timer::BATCH];
    let k = qs.pop(hart, now, &mut popped);
    if k == 0 {
        return;
    }
    // (OSP7: no `OBJ0`. Each timer raised and settled in one take of its `OBJ` (OSP4 review finding 4) through a view with this hart's interrupt answer,
    // whose wakes are made after the locks, as a device interrupt's (`with_irq_view`). The switch a wake asks for is made by the caller's tail, through
    // `need_resched`: this runs inside the timer interrupt, which must reach its own scheduler step on this hart and, in a window's nested trap, never
    // switches.)
    let popped = popped.get(..k).unwrap_or(&[]);
    // (no view: the hart's interrupt answer missing, a defect `with_irq_view` asserts in a debug build: F1, there is no fallback)
    let n = super::wake::with_irq_view(|v| ipc::timers_raise_in(v, popped, now)).unwrap_or(0);
    if n > 0 {
        TICK_RAISES.fetch_add(n as u64, Ordering::Relaxed);
        // (a count for the boot self-test: which hart the expiry ran on)
        crate::percpu::hart(hart)
            .timer_fired
            .fetch_add(n as u64, Ordering::Relaxed);
    }
}

/// The timers the tick raised with no object lock, since boot (`debug_stat` 346, OSP7).
pub static TICK_RAISES: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);

/// The CPU timers' tick (OF2, K19): this hart's charge found the CPU clocks of the subjects in `hits` at their alarms. **No `OBJ0`**: the buckets of the CPU
/// list those subjects hash to are taken one at a time (`CPUTIMERS`; a hit that names no subject walks the subjects, at most `SCAN_SUBJECTS` in one interrupt), the timers whose clocks have reached their
/// deadlines fire (at most one batch), each raised under its own `OBJ` through the hart's interrupt answer, as the monotonic tick's are, and their waiters woken
/// after the locks. A full batch means more may be due, and the hart's hit is raised again (the subjects with timers still due, and `walk` while a walk of every subject is unfinished) so that its next event is now.
pub fn cpu_tick(hart: usize, hits: kcore::cpuclock::CpuHits) {
    // (no view: the hart's interrupt answer missing, a defect a debug build asserts: nothing is armed before the user state exists)
    let (n, again) = super::wake::with_irq_view(|v| ipc::cpu_timers_expire_again(v, hits))
        .unwrap_or((0, kcore::cpuclock::CpuHits::NONE));
    if n > 0 {
        crate::percpu::hart(hart)
            .timer_fired
            .fetch_add(n as u64, Ordering::Relaxed);
    }
    if again.any() {
        crate::thread::raise_cpu_hits(hart, again);
    }
}

/// Move the timers homed on the hart going offline to an online one (`hart_idle_step`, interrupts off): a budget at a time, each under its own `OBJ`, out of
/// the old hart's `TIMERQ` and into the new one's, one at a time. Returns how many are left; the destination is poked so that it arms its hardware timer for
/// what it was given.
pub fn evacuate(from: usize) -> usize {
    const BUDGET: usize = 64;
    if !super::USER_READY.load(Ordering::Acquire) {
        return 0;
    }
    // the first online hart but `from` (no set: the destination is the lowest index)
    let Some(to) = (0..crate::smp::started()).find(|&i| i != from && crate::smp::is_online(i))
    else {
        return 0; // (the last online hart cannot go offline: nothing to do)
    };
    // (F3: no `OBJ0`: each timer under its own `OBJ`, one queue's `TIMERQ` at a time, through the hart's view)
    let left =
        super::wake::with_irq_view(|v| ipc::timers_migrate_in(v, from, to, BUDGET)).unwrap_or(0);
    crate::smp::send_ipi(to, crate::percpu::IPI_RESCHED);
    left
}

/// Boot self-test hooks (`smp_tests::timers_fire_on_every_hart_and_after_one_goes_offline`): a timer in the kernel's own table, armed from the calling
/// hart, with the same environment and the same re-arming of the hart's hardware timer as the `timer_set` call.
#[cfg(not(feature = "release"))]
pub mod probe {
    use super::*;

    /// A timer for the kernel's own table (charged to the root).
    pub fn make() -> Result<Handle, abi::status::Status> {
        let env = crate::thread::timer_env(abi::syscall::TIMER_CREATE);
        kernel_call(|objs, kt| {
            with_quota(kcore::job::Payer::unpoliced(JobId::ROOT), |q| {
                ipc::timer_create_in(objs, &mut kt.lock(), &env, q)
            })
        })?
    }

    /// Arm `t` for the absolute `deadline` (ns) on the calling hart, which is the hart it fires on; returns that hart.
    pub fn arm(t: Handle, deadline: u64) -> Result<usize, abi::status::Status> {
        arm_every(t, deadline, 0)
    }

    /// `arm`, with a period.
    pub fn arm_every(t: Handle, deadline: u64, period: u64) -> Result<usize, abi::status::Status> {
        kernel_call(|objs, kt| {
            // (the hart the timer is homed on is the one whose hardware timer is re-armed)
            crate::irq::off(|| {
                let env = crate::thread::timer_env(abi::syscall::TIMER_SET);
                let spec = kcore::timer::Spec {
                    clock: abi::timer::CLOCK_MONOTONIC,
                    deadline,
                    period,
                    slack: Some(0),
                };
                ipc::timer_set_in(objs, kt, t, &env, (spec, 0))?;
                crate::thread::program_timer();
                Ok(env.hart)
            })
        })?
    }

    /// Arm `t` on a CPU clock (OF2: `CLOCK_THREAD_CPU` with a thread's id, or `CLOCK_PROCESS_CPU` with a process clock's tag) for the absolute CPU time
    /// `deadline`, with the same re-arming of the hart's hardware timer as the call.
    pub fn arm_cpu(
        t: Handle,
        subject: kcore::timer::CpuSubject,
        deadline: u64,
    ) -> Result<(), abi::status::Status> {
        let clock = match subject {
            kcore::timer::CpuSubject::Process(_) => abi::timer::CLOCK_PROCESS_CPU,
            _ => abi::timer::CLOCK_THREAD_CPU,
        };
        kernel_call(|objs, kt| {
            crate::irq::off(|| {
                let spec = kcore::timer::Spec {
                    clock,
                    deadline,
                    period: 0,
                    slack: Some(0),
                };
                ipc::timer_set_cpu_in(objs, kt, t, spec, subject)?;
                crate::thread::timer_call_done();
                Ok(())
            })
        })?
    }

    /// `timer_take` on the calling hart, with the same re-arming of its hardware timer as the call.
    pub fn take(t: Handle) -> Result<u64, abi::status::Status> {
        kernel_call(|objs, kt| {
            crate::irq::off(|| {
                let env = crate::thread::timer_env(abi::syscall::TIMER_TAKE);
                let n = ipc::timer_take_in(objs, kt, t, &env)?;
                crate::thread::program_timer();
                Ok(n)
            })
        })?
    }

    /// The hart `t` is homed on (where it will fire).
    pub fn homed_on(t: Handle) -> Option<usize> {
        // (the lookup pins an epoch: preemption off)
        crate::irq::off(|| {
            let (_, hart) = ipc::resolve_with(
                registry()?,
                ktable(),
                t,
                Some(abi::info::kind::TIMER),
                abi::rights::Rights::NONE,
                |o| match o {
                    ipc::KObj::Timer(tm) => Some(tm.timer.hart()),
                    _ => None,
                },
            )
            .ok()?;
            hart
        })
    }

    /// Is `t` signalled?
    pub fn signalled(t: Handle) -> bool {
        crate::irq::off(|| {
            registry().is_some_and(|reg| {
                ipc::signals_of(reg, ktable(), t).is_ok_and(|v| v & abi::signals::SIGNALED != 0)
            })
        })
    }

    /// Close `t`.
    pub fn close(t: Handle) {
        ktable_close(t);
    }
}
