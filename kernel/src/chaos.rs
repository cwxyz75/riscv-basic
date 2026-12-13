//! Schedule perturbation (KT7, feature `chaos`): seeded random delays at the points where harts race, so that interleavings QEMU's regular
//! scheduling of harts never produces get tried. With the feature off, `point` is an empty function and the hooks compile to nothing.
//!
//! The seed comes from the boot argument `chaos=<seed>` (`-append`). Each hart has its own generator (`kcore::chaos`), seeded from the seed
//! and the hart's index, so one hart's delays do not depend on what the others did. At a hook point the generator says "spin N
//! iterations" one time in eight (N at most 2000); interrupts stay as they are.

/// Where a delay can be injected (only for the log: every point is treated alike).
#[derive(Clone, Copy)]
#[allow(dead_code)]
pub enum Point {
    /// Just after a lock was taken (the lock is held while the delay runs: longer hold times).
    Acquired,
    /// Just after a lock was released.
    Released,
    /// Before an inter-hart interrupt is sent.
    BeforeIpi,
    /// At the entry of the scheduler's switch.
    Schedule,
    /// Before the trap handler returns to user mode.
    ReturnToUser,
    /// Between a big read's take or claim and its copy-out (T266, T233-a; OD161: `finish_read_free`, the message held or the bytes claimed, not yet taken): no lock is held,
    /// interrupts are on, and a delay here also **yields**, so another thread (of another process, perhaps) runs and returns to user
    /// mode on this hart before the reader copies out.
    CopyOut,
    /// At the stage boundaries of a process's teardown (T265): after it is taken out of the table, after its handles are closed and its
    /// objects swept, and before its job is credited (no lock is held at any of them). A delay here widens the windows in which another
    /// hart kills, closes or counts the same process or its job.
    Teardown,
}

#[cfg(not(feature = "chaos"))]
#[inline(always)]
pub fn point(_: Point) {}

#[cfg(not(feature = "chaos"))]
pub fn init() {}

#[cfg(not(feature = "chaos"))]
pub fn size_for(_: usize) {}

#[cfg(feature = "chaos")]
mod on {
    use super::Point;
    use core::sync::atomic::{AtomicBool, AtomicU64, Ordering};
    use kcore::chaos::Chaos;

    static ENABLED: AtomicBool = AtomicBool::new(false);
    /// Which hook points are live (bit per `Point`); the boot argument `chaospoints=<mask>` narrows it, to find the point a failing seed needs.
    static MASK: AtomicU64 = AtomicU64::new(!0);
    /// Each hart's generator state, touched only by that hart.
    static STATE: crate::percpu::Table<AtomicU64> =
        crate::percpu::Table::new(AtomicU64::new(0), || AtomicU64::new(0));

    /// Size the per-hart generator table (OD279).
    pub fn size_for(harts: usize) {
        STATE.init(harts);
    }
    /// How many delays were injected (a diagnostic the boot prints).
    pub static DELAYS: AtomicU64 = AtomicU64::new(0);

    /// Read `chaos=<seed>` from the kernel command line and seed every hart's generator. No argument: no chaos.
    pub fn init() {
        let Some(seed) = crate::dtb::boot_arg_value("chaos=").and_then(|v| v.parse::<u64>().ok())
        else {
            return;
        };
        for (hart, slot) in STATE.iter().enumerate() {
            slot.store(Chaos::new(seed, hart).to_raw(), Ordering::Relaxed);
        }
        if let Some(m) =
            crate::dtb::boot_arg_value("chaospoints=").and_then(|v| v.parse::<u64>().ok())
        {
            MASK.store(m, Ordering::Relaxed);
        }
        ENABLED.store(true, Ordering::SeqCst);
        let _ = core::fmt::Write::write_fmt(
            &mut crate::console::Console,
            format_args!("kernel: chaos seed {seed}\n"),
        );
    }

    pub fn point(p: Point) {
        if !ENABLED.load(Ordering::Relaxed) || MASK.load(Ordering::Relaxed) & (1 << p as u32) == 0 {
            return;
        }
        let hart = crate::percpu::this().index.load(Ordering::Relaxed);
        let Some(slot) = STATE.try_get(hart) else {
            return;
        };
        let mut g = Chaos::from_raw(slot.load(Ordering::Relaxed));
        let delay = match p {
            Point::Acquired | Point::Released => g.next_delay_one_in(kcore::chaos::ONE_IN_LOCKS),
            _ => g.next_delay(),
        };
        slot.store(g.to_raw(), Ordering::Relaxed);
        if let Some(n) = delay {
            DELAYS.fetch_add(1, Ordering::Relaxed);
            for _ in 0..n {
                core::hint::spin_loop();
            }
            if matches!(p, Point::CopyOut) {
                // (the one point where no lock is held and the thread may be switched out: `kernel/src/user/trap.rs`, before `finish_read_free`)
                crate::thread::yield_now();
            }
        }
    }
}

#[cfg(feature = "chaos")]
pub use on::{init, point, size_for};
