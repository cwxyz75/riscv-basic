//! A creating call's wait for the collector's pass under shuttle (ORG3, P10): the pass's results are written by the collector in one order (`last_freed`, then
//! `ended_at`, the number that says the pass ended) and **read once each by the call, in the reverse order** (`unfinished`, `ended_at`, `last_freed`), so a call
//! that sees the pass ended sees what it freed (or a later pass's count). A call that reads `last_freed` first can see the **previous** pass's zero with the new
//! pass's end, and answer NO_MEMORY at once on "the pass freed nothing", when it freed room for the retry.
//!
//! The model: the call has waited once (it is covered by events 1); a pass that began at event 1 ends, having freed 5, while the call polls; one more event
//! has happened since, so no answer is owed by "nothing was dropped" either. No second pass runs. The call must never be answered: it waits for the next pass.
//!
//! Negative control: `fault-room-read-last-first` (the call reads `last_freed` before `ended_at`): some interleaving answers it.
//!
//!   RUSTFLAGS="--cfg shuttle" cargo test -p kcore --release --test collector_room --target-dir target/shuttle
//!   RUSTFLAGS="--cfg shuttle" cargo test -p kcore --release --features fault-room-read-last-first --test collector_room --target-dir target/neg-shuttle
#![cfg(shuttle)]

use kcore::object::{RoomStep, RoomWait};
use shuttle::{sync::Arc, thread};

fn model() {
    let owned = kcore::ipc::KOwned::new();
    let shared = owned.reg.shared().clone();
    shared.note_event();
    let mut w = RoomWait::new();
    assert_eq!(shared.room_step(&mut w, true), RoomStep::Wait);
    // (a pass begins at event 1, and a drop follows it)
    shared.pass_begins();
    shared.note_event();
    let collector = {
        let shared = shared.clone();
        thread::spawn(move || shared.pass_ended(5))
    };
    for _ in 0..4 {
        assert_eq!(
            shared.room_step(&mut w, true),
            RoomStep::Wait,
            "a call was answered on a freed count of zero while the pass that ended freed 5"
        );
        thread::yield_now();
    }
    collector.join().unwrap();
    let _ = Arc::new(());
}

#[test]
fn a_call_that_sees_the_pass_ended_sees_what_it_freed() {
    // (T346, OD160: a search from a fixed seed, run first so that `fault-room-read-last-first` is caught on every run. The random scheduler does not
    // reach it in a run's worth of schedules; the PCT scheduler from seed 0 showed it in fewer than 200 iterations, so 1000 are a few times that.)
    shuttle::Runner::new(
        shuttle::scheduler::PctScheduler::new_from_seed(0, 3, 1000),
        Default::default(),
    )
    .run(model);
    shuttle::check_pct(model, 3000, 3);
    shuttle::check_random(model, 3000);
}

/// T346 (OD160): schedules known to show the control, each a "failing seed" a run with the fault printed.
const KNOWN: &[u64] = &[];
