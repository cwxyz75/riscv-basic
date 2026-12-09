//! Stopping the other harts for a reading (MLK1, OD315 (1)): the frame ledger's audit (`ledger::read`) needs the books as they stand at one moment, and
//! no lock covers them any more (`FRAME` is taken by no frame operation: a record is a compare-and-swap, a family's published frames and an owner's count change
//! in one stretch with interrupts off). So the audit stops every other hart first, then takes its locks and reads, then lets them go. A debug and test path:
//! no program's call reaches it but `debug_stat` 230, and the idle loop's check (`ledger::debug_audit_if_asked`).
//!
//! **How a hart stops.** An inter-hart interrupt (`IPI_PAUSE`) is taken only where the hart has interrupts on, which is where it holds no spin lock and is in
//! no frame operation, no memory section and no entry of the ledger's gate (each keeps interrupts off from its first step to its last); the handler
//! (`smp::ipi_interrupt`, through [`park`]) records that it has stopped and spins, with interrupts off, until the audit is done. So a stopped hart is
//! never half way through a change of what the audit reads, and holds nothing the audit will take. A hart that is waiting for a lock (interrupts off) is
//! stopped when it gets it and its section ends.
//!
//! **Who may call it.** A hart holding no lock, as any lock a stopped hart could be waiting for would make the audit wait for it for ever; interrupts are off
//! for the audit (a hart that waits for the right to stop the others stops itself if another hart is stopping them, so two audits do not wait for each other).
//!
//! **A hart that comes up meanwhile** (`park_if_held`, after it sets its online flag) stops itself if the others are being held: the audit reads the online
//! flags after it announces the hold (both sides `SeqCst`), so a hart is either asked or stops itself.

use crate::percpu::{self, Table};
use core::sync::atomic::{fence, AtomicBool, AtomicU64, AtomicUsize, Ordering};

/// No hart.
const NONE: usize = usize::MAX;

/// The hart that is stopping the others (one at a time), or `NONE`.
static OWNER: AtomicUsize = AtomicUsize::new(NONE);
/// The others are to stay stopped.
static HOLD: AtomicBool = AtomicBool::new(false);
/// Stops begun (the generation a hart's acknowledgement names).
static GEN: AtomicU64 = AtomicU64::new(0);
/// The generation each hart last stopped in.
static ACKS: Table<AtomicU64> = Table::new(AtomicU64::new(0), || AtomicU64::new(0));

/// Size the per-hart table (OD279).
pub fn size_for(harts: usize) {
    ACKS.init(harts);
}

fn me() -> usize {
    percpu::this().index.load(Ordering::Relaxed)
}

/// Stop this hart where it is until the hold ends, saying so (the IPI handler's work, and the inline stop of a hart that waits for the right to stop the others):
/// a hart that is not asked finds no hold and returns. A stale message (the hold ended before it was taken) does the same.
pub fn park() {
    let h = me();
    // (no watchdog here: a hart that waits as long as the audit reads is doing what it was asked; the audit's own wait for the acknowledgements has one)
    while HOLD.load(Ordering::SeqCst) {
        if let Some(a) = ACKS.try_get(h) {
            a.store(GEN.load(Ordering::SeqCst), Ordering::SeqCst);
        }
        core::hint::spin_loop();
    }
}

/// A hart that has just set its online flag: stop if the others are being held (the audit may have read the flags before it was set).
pub fn park_if_held() {
    fence(Ordering::SeqCst);
    park();
}

/// The others stopped (see the module's text); they go on when this goes.
#[must_use]
pub struct Stopped {
    was: bool,
}

/// Stop every other online hart where it is (interrupts on there), and keep them stopped until the guard goes. Interrupts are off on this hart until then.
/// The caller holds no lock.
#[allow(clippy::panic)] // INVARIANT: a stop inside a stop on one hart is a kernel bug (the hart would wait for itself)
pub fn stop_others() -> Stopped {
    // (a hart that waits for a lock with interrupts off never takes the stop: the caller holds none, or the audit would wait for that hart for ever)
    debug_assert!(
        !crate::bkl::holds() && !crate::kmem::in_ledger(),
        "the other harts are stopped by a hart that holds the object lock or the ledger's gate"
    );
    let was = crate::irq::save_and_disable();
    let h = me();
    assert!(
        OWNER.load(Ordering::Relaxed) != h,
        "a hart stopping the others, stopping them again"
    );
    // (the right to stop them: one hart at a time; a hart that waits for it stops itself for the one that has it)
    while OWNER
        .compare_exchange(NONE, h, Ordering::SeqCst, Ordering::SeqCst)
        .is_err()
    {
        park();
        core::hint::spin_loop();
    }
    // (the hold before the generation: a hart that reads the new generation is already held, so it cannot acknowledge it and go on)
    HOLD.store(true, Ordering::SeqCst);
    let generation = GEN.fetch_add(1, Ordering::SeqCst).wrapping_add(1);
    fence(Ordering::SeqCst);
    let started = crate::smp::started();
    for i in (0..started).filter(|&i| i != h && percpu::hart(i).online.load(Ordering::SeqCst)) {
        crate::smp::send_ipi(i, percpu::IPI_PAUSE);
    }
    for i in (0..started).filter(|&i| i != h && percpu::hart(i).online.load(Ordering::SeqCst)) {
        let mut spins = 0u64;
        while ACKS
            .try_get(i)
            .is_some_and(|a| a.load(Ordering::SeqCst) != generation)
        {
            // (an offline hart that went offline after the first look is no longer waited for)
            if !percpu::hart(i).online.load(Ordering::SeqCst) {
                break;
            }
            core::hint::spin_loop();
            crate::bkl::gate_watchdog(
                &mut spins,
                "a hart asked to stop for the frame ledger's audit",
            );
        }
    }
    Stopped { was }
}

impl Drop for Stopped {
    fn drop(&mut self) {
        HOLD.store(false, Ordering::SeqCst);
        OWNER.store(NONE, Ordering::SeqCst);
        crate::irq::restore(self.was);
    }
}
