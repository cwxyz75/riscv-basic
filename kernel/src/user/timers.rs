//! The kernel timer object's side of the machine (OF1): the cells the tick reads without the object lock, the expiry the tick runs with it, and the move of a
//! hart's timers when the hart goes offline. The table itself is `kcore::timer`, reached only under the object lock like every other kernel object, so this
//! adds no lock class: an expiry is the tick taking the object lock (class OBJ, the same entry every other trap path uses) when, and only when, a timer is due.

use super::*;

/// The per-hart look-ahead the tick and `program_timer` read with no lock (published by the table under the object lock).
/// The hints are made at `init` for the machine's hart count (OD279) and live for ever; null before.
static TIMER_HINTS: core::sync::atomic::AtomicPtr<kcore::timer::Hints> =
    core::sync::atomic::AtomicPtr::new(core::ptr::null_mut());

/// The hints, or `None` before `init`.
fn hints() -> Option<&'static kcore::timer::Hints> {
    // SAFETY: the pointer is null or the one `init` leaked (a `Box` made once, never freed or moved), so a shared reference to it is valid for ever.
    unsafe { TIMER_HINTS.load(Ordering::Acquire).as_ref() }
}

/// Make the table serve every hart that was started and give it the hints (boot, with the user state, after the secondaries are up).
#[allow(clippy::expect_used)] // INVARIANT: boot only, on a heap that has not been used yet
pub(super) fn init(objs: &mut ipc::Kobjs) {
    // (the table makes room for the harts here: a failure this early is the boot heap being out of memory)
    objs.timers
        .set_harts(crate::smp::started())
        .expect("the per-hart timer queues");
    let hints: &'static kcore::timer::Hints = alloc::boxed::Box::leak(alloc::boxed::Box::new(
        kcore::timer::Hints::new(crate::smp::started()),
    ));
    TIMER_HINTS.store(core::ptr::from_ref(hints).cast_mut(), Ordering::Release);
    objs.timers.set_hints(hints);
    objs.timers.set_cpu_source(crate::thread::cpu_source()); // (OF2)
}

/// Is a timer on `hart` due at `now`? Two loads, no lock; false before the user state exists.
pub fn due(hart: usize, now: u64) -> bool {
    super::USER_READY.load(Ordering::Acquire) && hints().is_some_and(|h| h.due(hart, now))
}

/// The hard expiry of the first timer on `hart` (what its hardware timer must be armed for), or `None`. No lock.
pub fn next_hard(hart: usize) -> Option<u64> {
    hints().and_then(|h| h.hard(hart))
}

/// Expire what is due on `hart` at `now` (the tick, trap context, interrupts off): under the object lock, at most one batch; the signalled timers' waiters
/// are woken in the same section. What stays due is picked up by the next tick, which `program_timer` arms at once.
pub fn tick(hart: usize, now: u64) {
    // (the lock is taken and let go by hand, not by `irq::without`: the end of an outermost `without` is a preemption point, and this runs inside the timer
    // interrupt, which must reach its own scheduler step on this hart and, in a window's nested trap, never switches. The switch the wake asks for is made
    // by the caller's tail, through `need_resched`.)
    let held = crate::bkl::holds();
    if !held {
        crate::bkl::lock();
    }
    let n = with_state(|s| ipc::timers_expire(&mut s.objs, hart, now));
    if n > 0 {
        // (a count for the boot self-test: which hart the expiry ran on)
        crate::percpu::hart(hart)
            .timer_fired
            .fetch_add(n as u64, Ordering::Relaxed);
    }
    if !held {
        crate::bkl::unlock();
    }
}

/// The CPU timers' tick (OF2): this hart's charge found a thread's or a process's CPU clock at its alarm. Under the object lock, taken and let go by hand as `tick`
/// does, the timers on CPU clocks whose deadline has been reached fire (at most one batch), their waiters are woken in the same section; a full batch means more
/// may be due, and the hart's hit is raised again so that its next event is now.
pub fn cpu_tick(hart: usize) {
    let held = crate::bkl::holds();
    if !held {
        crate::bkl::lock();
    }
    let n = with_state(|s| ipc::cpu_timers_expire(&mut s.objs));
    if n > 0 {
        crate::percpu::hart(hart)
            .timer_fired
            .fetch_add(n as u64, Ordering::Relaxed);
    }
    if n >= kcore::timer::BATCH {
        crate::thread::raise_cpu_hit(hart);
    }
    if !held {
        crate::bkl::unlock();
    }
}

/// Move the timers homed on the hart going offline to an online one (`hart_idle_step`, interrupts off): a budget at a time. Returns how many are left; the
/// destination is poked so that it arms its hardware timer for what it was given.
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
    let left = crate::bkl::ensure(|| with_state(|s| s.objs.timers.migrate(from, to, BUDGET)));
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
        locked_state(|s| {
            with_quota(kcore::job::Payer::unpoliced(JobId::ROOT), |q| {
                ipc::timer_create_in(&mut s.objs, &mut s.ktable, &env, q)
            })
        })
    }

    /// Arm `t` for the absolute `deadline` (ns) on the calling hart, which is the hart it fires on; returns that hart.
    pub fn arm(t: Handle, deadline: u64) -> Result<usize, abi::status::Status> {
        arm_every(t, deadline, 0)
    }

    /// `arm`, with a period.
    pub fn arm_every(t: Handle, deadline: u64, period: u64) -> Result<usize, abi::status::Status> {
        crate::irq::off(|| {
            let env = crate::thread::timer_env(abi::syscall::TIMER_SET);
            let spec = kcore::timer::Spec {
                clock: abi::timer::CLOCK_MONOTONIC,
                deadline,
                period,
                slack: Some(0),
            };
            locked_state(|s| ipc::timer_set_in(&mut s.objs, &s.ktable, t, &env, (spec, 0)))?;
            crate::thread::program_timer();
            Ok(env.hart)
        })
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
        crate::irq::off(|| {
            let spec = kcore::timer::Spec {
                clock,
                deadline,
                period: 0,
                slack: Some(0),
            };
            locked_state(|s| ipc::timer_set_cpu_in(&mut s.objs, &s.ktable, t, spec, subject))?;
            crate::thread::timer_call_done();
            Ok(())
        })
    }

    /// `timer_take` on the calling hart, with the same re-arming of its hardware timer as the call.
    pub fn take(t: Handle) -> Result<u64, abi::status::Status> {
        crate::irq::off(|| {
            let env = crate::thread::timer_env(abi::syscall::TIMER_TAKE);
            let n = locked_state(|s| ipc::timer_take_in(&mut s.objs, &s.ktable, t, &env))?;
            crate::thread::program_timer();
            Ok(n)
        })
    }

    /// The hart `t` is homed on (where it will fire).
    pub fn homed_on(t: Handle) -> Option<usize> {
        locked_state(|s| {
            let (_, slot) = ipc::resolve_with(
                &s.objs,
                &s.ktable,
                t,
                Some(abi::info::kind::TIMER),
                abi::rights::Rights::NONE,
                |o| match o {
                    ipc::KObj::Timer(tm) => Some(tm.slot),
                    _ => None,
                },
            )
            .ok()?;
            s.objs.timers.hart_of(slot?)
        })
    }

    /// Is `t` signalled?
    pub fn signalled(t: Handle) -> bool {
        locked_state(|s| {
            ipc::signals_of(&s.objs, &s.ktable, t).is_ok_and(|v| v & abi::signals::SIGNALED != 0)
        })
    }

    /// Close `t`.
    pub fn close(t: Handle) {
        ktable_close(t);
    }
}
