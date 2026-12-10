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
use core::sync::atomic::{AtomicU64, Ordering};
use kcore::quiesce::Gate;

/// The protocol (`kcore::quiesce`, modelled under loom and shuttle in `kcore/tests/quiesce_concurrency.rs`).
static GATE: Gate = Gate::new();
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
    if let Some(mine) = ACKS.try_get(me()) {
        if GATE.park(mine) {
            // (T284: the stretch was the kernel's, not the host's: what fell due meanwhile is not lateness the pause detector may count)
            crate::pause::stop_ended();
        }
    }
}

/// A hart that has just set its online flag: stop if the others are being held (the audit may have read the flags before this one was set).
pub fn park_if_held() {
    if let Some(mine) = ACKS.try_get(me()) {
        if GATE.park_if_held(mine) {
            crate::pause::stop_ended();
        }
    }
}

/// The others stopped (see the module's text); they go on when this goes.
#[must_use]
pub struct Stopped {
    was: bool,
}

/// Stop every other online hart where it is (interrupts on there), and keep them stopped until the guard goes. Interrupts are off on this hart until then.
/// **The caller holds no lock** (the rule: a hart waiting for a lock has interrupts off and never takes the stop, so a stopper holding a lock it waits for
/// would wait for ever; INVARIANTS K5).
pub fn stop_others() -> Stopped {
    // (a hart that waits for a lock with interrupts off never takes the stop: the caller holds none, or the audit would wait for that hart for ever)
    debug_assert!(
        !crate::bkl::holds() && !crate::kmem::in_ledger(),
        "the other harts are stopped by a hart that holds the object lock or the ledger's gate"
    );
    let was = crate::irq::save_and_disable();
    debug_assert!(
        percpu::this().held.with(|h| h.is_empty()),
        "the other harts are stopped by a hart that holds a lock"
    );
    let h = me();
    GATE.begin(
        h,
        crate::smp::started(),
        &|i| ACKS.get(i),
        &|i| percpu::hart(i).online.load(Ordering::SeqCst),
        &|i| crate::smp::send_ipi(i, percpu::IPI_PAUSE),
        &|spins, what| crate::bkl::gate_watchdog(spins, what),
    );
    percpu::this().stopping.store(true, Ordering::Relaxed);
    Stopped { was }
}

impl Drop for Stopped {
    fn drop(&mut self) {
        percpu::this().stopping.store(false, Ordering::Relaxed);
        GATE.end();
        crate::pause::stop_ended();
        crate::irq::restore(self.was);
    }
}
