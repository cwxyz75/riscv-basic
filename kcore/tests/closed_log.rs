//! KSC4, ORG1: the registry's count of destroyed peers (`Object::close_watch`, `Shared::dead_peers_take`). An owner that keeps ends of channels and wants to know
//! which have lost their peer (a pager's request channel, a job's exception channel) looks at what it keeps once for the deaths since its last look: the
//! registry adds one to a counter of the watch's kind when a watched survivor is told its peer is gone (after the survivor's word is stored), and the owner's
//! reaper swaps the counter to 0 and scans when it was not 0. The owner's view must equal the scan it replaces after every step of a random run: **no death is
//! missed** (an end whose peer has gone is found by the reaper that swaps after it), and the count allocates nothing and has no room to run out of.
#[cfg(not(any(loom, shuttle)))]
mod common;

#[cfg(not(any(loom, shuttle)))]
mod plain {
    use super::common::{Rng, SEEDS, STEPS};

    use kcore::handle::HandleTable;
    use kcore::ipc::{self};
    use kcore::object::{ObjId, CLOSE_JOB_EXC, CLOSE_PAGER};

    /// The oracle: every watched end (by tag) whose peer has gone, as a scan of what the owner keeps.
    fn scan(
        reg: &kcore::object::Registry<kcore::ipc::KObj>,
        table: &HandleTable,
        owned: &[(u64, abi::Handle)],
    ) -> Vec<u64> {
        let mut v: Vec<u64> = owned
            .iter()
            .filter(|(_, h)| ipc::channel_peer_closed(reg, table, *h))
            .map(|(t, _)| *t)
            .collect();
        v.sort_unstable();
        v
    }

    fn run(seed: u64) {
        let mut rng = Rng::new(seed);
        let mut own_reg = kcore::ipc::KOwned::new();
        let mut reg = own_reg.cx();
        let mut table = HandleTable::new(512);
        // the owner's watched ends (kernel ends, kept in `table`) with their tags, and the user ends it handed out
        let mut owned: Vec<(u64, abi::Handle)> = Vec::new();
        let mut users: Vec<(u64, abi::Handle)> = Vec::new();
        let mut next_tag = 1u64;
        // what the owner's reaper has found so far (a reaped end stays closed: the scan keeps finding it)
        let mut reaped: Vec<u64> = Vec::new();
        for step in 0..STEPS {
            let ctx = format!("seed {seed} step {step}");
            match rng.below(8) {
                0 | 1 if owned.len() < 60 => {
                    let (k, u) = ipc::channel_create(&mut reg, &mut table).unwrap();
                    ipc::channel_watch_peer_close(&mut reg, &table, k, CLOSE_PAGER, next_tag)
                        .unwrap();
                    owned.push((next_tag, k));
                    users.push((next_tag, u));
                    next_tag += 1;
                }
                2 | 3 if !users.is_empty() => {
                    // the peer goes
                    let i = rng.below(users.len() as u64) as usize;
                    let (_, u) = users.remove(i);
                    table.close(&mut reg, u).unwrap();
                }
                4 if !owned.is_empty() => {
                    // the watched end itself is closed first (its own end goes: its watch ends with it)
                    let i = rng.below(owned.len() as u64) as usize;
                    let (tag, k) = owned.remove(i);
                    table.close(&mut reg, k).unwrap();
                    reaped.retain(|t| *t != tag);
                }
                5 => {
                    // the owner's reaper: a swap, and a scan when it was not 0
                    if reg.shared().dead_peers_take(CLOSE_PAGER) != 0 {
                        for t in scan(&reg, &table, &owned) {
                            if !reaped.contains(&t) {
                                reaped.push(t);
                            }
                        }
                    }
                }
                _ => {}
            }
            // no death is missed: an end the reaper has not found whose peer has gone says so in the counter
            let missed: Vec<u64> = scan(&reg, &table, &owned)
                .into_iter()
                .filter(|t| !reaped.contains(t))
                .collect();
            if !missed.is_empty() {
                assert_ne!(
                    reg.shared().dead_peers_pending(CLOSE_PAGER),
                    0,
                    "{ctx}: {missed:?} lost its peer and the counter says nothing"
                );
            }
            assert_eq!(
                reg.shared().dead_peers_pending(CLOSE_JOB_EXC),
                0,
                "{ctx}: no job watch was made"
            );
        }
    }

    #[test]
    fn the_count_of_destroyed_peers_misses_no_death() {
        for seed in 0..SEEDS {
            run(seed);
        }
    }

    /// A watch is refused on an end that is not a live channel, or whose peer has gone already, or that is watched; nothing changes then.
    #[test]
    fn a_watch_is_refused_where_it_means_nothing() {
        let mut own_reg = kcore::ipc::KOwned::new();
        let mut reg = own_reg.cx();
        let mut table = HandleTable::new(16);
        let (k, u) = ipc::channel_create(&mut reg, &mut table).unwrap();
        let ev = ipc::event_create(&mut reg, &mut table).unwrap();
        assert_eq!(
            ipc::channel_watch_peer_close(&mut reg, &table, ev, CLOSE_PAGER, 1),
            Err(abi::status::Status::BadHandle)
        );
        assert_eq!(
            ipc::channel_watch_peer_close(&mut reg, &table, abi::Handle(999), CLOSE_PAGER, 1),
            Err(abi::status::Status::BadHandle)
        );
        assert_eq!(
            ipc::channel_watch_peer_close(&mut reg, &table, k, 7, 1),
            Err(abi::status::Status::InvalidArgs)
        );
        ipc::channel_watch_peer_close(&mut reg, &table, k, CLOSE_PAGER, 1).unwrap();
        assert_eq!(
            ipc::channel_watch_peer_close(&mut reg, &table, k, CLOSE_PAGER, 2),
            Err(abi::status::Status::BadState),
            "one watch to an end"
        );
        assert_eq!(reg.shared().dead_peers_pending(CLOSE_PAGER), 0);
        table.close(&mut reg, u).unwrap();
        assert_eq!(
            reg.shared().dead_peers_pending(CLOSE_PAGER),
            1,
            "the watch fired"
        );
        assert_eq!(reg.shared().dead_peers_take(CLOSE_PAGER), 1);
        assert_eq!(reg.shared().dead_peers_take(CLOSE_PAGER), 0, "taken");
        assert_eq!(
            ipc::channel_watch_peer_close(&mut reg, &table, k, CLOSE_JOB_EXC, 3),
            Err(abi::status::Status::BadState),
            "the peer is gone already"
        );
    }

    /// An end that is not watched, or whose watch ended with it, counts nothing; a watched end's peer destroyed by the sweep counts once.
    #[test]
    fn the_sweep_counts_a_death_once() {
        let mut own_reg = kcore::ipc::KOwned::new();
        let mut reg = own_reg.cx();
        let mut table = HandleTable::new(64);
        // a watched kernel end whose user end is only reachable from a cycle
        let (k, u) = ipc::channel_create(&mut reg, &mut table).unwrap();
        ipc::channel_watch_peer_close(&mut reg, &table, k, CLOSE_PAGER, 5).unwrap();
        let (x, y) = ipc::channel_create(&mut reg, &mut table).unwrap();
        // u goes into x's peer's queue and y goes into ... the cycle: x and y each hold the other's end
        let (a, b) = ipc::channel_create(&mut reg, &mut table).unwrap();
        ipc::channel_write(&mut reg, &mut table, x, b"", &[u]).unwrap();
        ipc::channel_write(&mut reg, &mut table, a, b"", &[y]).unwrap();
        // close the handles to everything but k: x, a, b stay referenced by queued messages, y by a's peer queue
        for h in [x, y, a, b] {
            let _ = table.close(&mut reg, h);
        }
        let roots: Vec<ObjId> = vec![table.get(k).unwrap().obj];
        reg.sweep(&roots);
        // the cycle is freed or not, whichever: the count must agree with the live ends
        let alive = !ipc::channel_peer_closed(&reg, &table, k);
        assert_eq!(
            reg.shared().dead_peers_take(CLOSE_PAGER),
            u64::from(!alive),
            "one death, once"
        );
    }
}

/// The reaper's swap against a watched peer's death on another thread, under the checkers: the death stores the survivor's word and then adds to the counter
/// (`Dying::peer_told`); the reaper swaps and then looks at the word. However the two interleave, once the death is over the next swap-and-look finds it:
/// an end is never left closed with the counter at 0 and nobody having seen it. Negative control `fault-dead-peers-store` (the swap is a load and a store: a
/// death between the two is lost) must fail it.
///
///   RUSTFLAGS="--cfg loom"    cargo test -p kcore --release --test closed_log
///   RUSTFLAGS="--cfg shuttle" cargo test -p kcore --release --test closed_log
///   RUSTFLAGS="--cfg shuttle" cargo test -p kcore --release --features fault-dead-peers-store --test closed_log
#[cfg(any(loom, shuttle))]
mod concurrent {
    use kcore::ipc::Kobjs;
    use kcore::object::CLOSE_PAGER;
    use kcore::sync::{AtomicBool, Ordering};
    use std::sync::Arc;

    #[cfg(loom)]
    use loom::thread;
    #[cfg(shuttle)]
    use shuttle::thread;

    fn model() {
        let mut own_reg = kcore::ipc::KOwned::new();
        let reg = own_reg.cx();
        let shared = reg.shared().clone();
        // two watched survivors; the word of each is what the owner's scan reads
        let words = Arc::new([AtomicBool::new(false), AtomicBool::new(false)]);
        let deaths = {
            let (shared, words) = (shared.clone(), words.clone());
            thread::spawn(move || {
                for w in words.iter() {
                    // (the survivor's word first, then the counter: `Dying::peer_told`)
                    w.store(true, Ordering::Release);
                    assert!(shared.dead_peer_bump_for_test(CLOSE_PAGER));
                }
            })
        };
        // the reaper: swap, then scan the words, as `reap_closed_channels`
        let mut seen = [false, false];
        for _ in 0..3 {
            if shared.dead_peers_take(CLOSE_PAGER) != 0 {
                for (s, w) in seen.iter_mut().zip(words.iter()) {
                    *s |= w.load(Ordering::Acquire);
                }
            }
            thread::yield_now();
        }
        deaths.join().unwrap();
        // the last reap, after the deaths: it finds whatever the earlier ones did not
        if shared.dead_peers_take(CLOSE_PAGER) != 0 {
            for (s, w) in seen.iter_mut().zip(words.iter()) {
                *s |= w.load(Ordering::Acquire);
            }
        }
        assert_eq!(seen, [true, true], "a death was missed by the reaper");
    }

    fn explore(f: impl Fn() + Send + Sync + 'static) {
        #[cfg(loom)]
        {
            let mut b = loom::model::Builder::new();
            b.preemption_bound = Some(3);
            b.check(f);
        }
        #[cfg(shuttle)]
        {
            let f = Arc::new(f);
            let g = f.clone();
            // T346 (OD160): a search from a fixed seed, run first so that `fault-dead-peers-store` is caught on every run: the PCT scheduler from seed 0
            // showed it within 5 iterations, so 100 are many times that. The same seed and count give the same schedules on every run.
            let h = f.clone();
            shuttle::Runner::new(
                shuttle::scheduler::PctScheduler::new_from_seed(0, 3, 100),
                Default::default(),
            )
            .run(move || h());
            shuttle::check_random(move || f(), 2000);
            shuttle::check_pct(move || g(), 2000, 3);
        }
    }

    #[test]
    fn a_death_beside_the_reapers_swap_is_never_missed() {
        explore(model);
    }
}
