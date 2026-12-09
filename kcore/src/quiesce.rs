//! The protocol that stops every other hart for a reading (MLK1, OD315 (1), OD344): the frame ledger's audit stops the others where they take an
//! interrupt, reads, and lets them go. The kernel's `quiesce` module is this gate over the machine's harts (the "send" is an inter-hart interrupt,
//! a hart's "interrupt point" is where it takes one); the loom and shuttle model `kcore/tests/quiesce_concurrency.rs` runs it with threads.
//!
//! * One hart stops the others at a time (`owner`, a compare-and-swap); a hart that waits for the right stops itself for the one that has it.
//! * The **hold** is set before the generation is bumped: a hart that reads a new generation is already held, so it cannot acknowledge it and go on.
//! * Each online hart is sent a message and acknowledges the generation from inside its wait; the stopper waits for every acknowledgement (a hart
//!   that goes offline meanwhile is no longer waited for).
//! * A hart that comes online meanwhile calls [`Gate::park_if_held`] after it sets its flag (both sides `SeqCst`: the stopper reads the flags after it
//!   sets the hold, so a hart is either asked or stops itself).

use crate::sync::{fence, spin_loop, AtomicBool, AtomicU64, AtomicUsize, Ordering};

/// No hart.
const NONE: usize = usize::MAX;

/// The state of the protocol, shared by every hart.
pub struct Gate {
    /// The hart that is stopping the others, or `NONE`.
    owner: AtomicUsize,
    /// The others are to stay stopped.
    hold: AtomicBool,
    /// Stops begun (the generation an acknowledgement names).
    generation: AtomicU64,
}

impl Default for Gate {
    fn default() -> Self {
        Gate::new()
    }
}

impl Gate {
    /// A gate with nobody stopping anybody.
    #[cfg(not(any(loom, shuttle)))]
    pub const fn new() -> Gate {
        Gate {
            owner: AtomicUsize::new(NONE),
            hold: AtomicBool::new(false),
            generation: AtomicU64::new(0),
        }
    }

    /// A gate with nobody stopping anybody (the model checkers' atomics are not `const`).
    #[cfg(any(loom, shuttle))]
    pub fn new() -> Gate {
        Gate {
            owner: AtomicUsize::new(NONE),
            hold: AtomicBool::new(false),
            generation: AtomicU64::new(0),
        }
    }

    /// Stop this hart where it is until the hold ends, acknowledging each generation it sees (`mine`: this hart's acknowledgement). `true` when it was held.
    /// A hart that is not asked finds no hold and returns; so does one whose message is stale (the hold ended before it was taken).
    pub fn park(&self, mine: &AtomicU64) -> bool {
        let mut held = false;
        while self.hold.load(Ordering::SeqCst) {
            held = true;
            mine.store(self.generation.load(Ordering::SeqCst), Ordering::SeqCst);
            spin_loop();
        }
        held
    }

    /// A hart that has just set its online flag: stop if the others are being held (the stopper may have read the flags before this one was set).
    pub fn park_if_held(&self, mine: &AtomicU64) -> bool {
        fence(Ordering::SeqCst);
        self.park(mine)
    }

    /// Stop the harts `0..harts` other than `me` that are `online`, sending each `send(i)` (the message that makes it call [`Gate::park`]); on return
    /// every one has acknowledged (or gone offline) and stays stopped until [`Gate::end`]. `ack(i)` is hart `i`'s acknowledgement. The caller holds no
    /// lock another hart could wait for with its interrupts off, and has its own interrupts off. `watch` is called on each turn of a wait (the kernel's deadlock
    /// detector: it counts the turns and reports a hart that waits too long).
    pub fn begin<'a>(
        &self,
        me: usize,
        harts: usize,
        ack: &dyn Fn(usize) -> &'a AtomicU64,
        online: &dyn Fn(usize) -> bool,
        send: &dyn Fn(usize),
        watch: &dyn Fn(&mut u64, &str),
    ) {
        // (a stop inside a stop on one hart would wait for itself for ever: refused loudly)
        assert!(
            self.owner.load(Ordering::SeqCst) != me,
            "a hart stopping the others, stopping them again"
        );
        let mut spins = 0u64;
        // (the right to stop them: one hart at a time; a hart that waits for it stops itself for the one that has it)
        while self
            .owner
            .compare_exchange(NONE, me, Ordering::SeqCst, Ordering::SeqCst)
            .is_err()
        {
            self.park(ack(me));
            spin_loop();
            watch(&mut spins, "the right to stop the other harts");
        }
        // (the hold before the generation: a hart that reads the new generation is already held, so it cannot acknowledge it and go on)
        // (negative control `fault-quiesce-generation-first`: the order the first version had)
        let g = if cfg!(feature = "fault-quiesce-generation-first") {
            let g = self
                .generation
                .fetch_add(1, Ordering::SeqCst)
                .wrapping_add(1);
            self.hold.store(true, Ordering::SeqCst);
            g
        } else {
            self.hold.store(true, Ordering::SeqCst);
            self.generation
                .fetch_add(1, Ordering::SeqCst)
                .wrapping_add(1)
        };
        self.wait(me, harts, g, ack, online, send, watch);
    }

    #[allow(clippy::too_many_arguments)] // (the arguments of `begin`, passed on, and the generation)
    fn wait<'a>(
        &self,
        me: usize,
        harts: usize,
        g: u64,
        ack: &dyn Fn(usize) -> &'a AtomicU64,
        online: &dyn Fn(usize) -> bool,
        send: &dyn Fn(usize),
        watch: &dyn Fn(&mut u64, &str),
    ) {
        fence(Ordering::SeqCst);
        for i in (0..harts).filter(|&i| i != me && online(i)) {
            send(i);
        }
        // (negative control `fault-quiesce-no-wait`: the stopper reads without waiting for the acknowledgements)
        if cfg!(feature = "fault-quiesce-no-wait") {
            return;
        }
        for i in (0..harts).filter(|&i| i != me && online(i)) {
            // (a hart that went offline after the first look is no longer waited for)
            let mut spins = 0u64;
            while ack(i).load(Ordering::SeqCst) != g && online(i) {
                spin_loop();
                watch(
                    &mut spins,
                    "a hart asked to stop for the frame ledger's audit",
                );
            }
        }
    }

    /// Let the others go.
    pub fn end(&self) {
        self.hold.store(false, Ordering::SeqCst);
        self.owner.store(NONE, Ordering::SeqCst);
    }
}
