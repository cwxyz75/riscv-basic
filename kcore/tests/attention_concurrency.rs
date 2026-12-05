//! The attention protocol (KSC2, INVARIANTS K6) under the concurrency checkers. Run with
//!   RUSTFLAGS="--cfg loom" cargo test -p kcore --release --test attention_concurrency
//! (`make os-models` does it, and the two negative controls). Without the cfg this file is empty. The protocol is sequentially consistent by
//! its fences, which loom models and shuttle's interleavings alone cannot show wrong, so loom is the checker.
//!
//! The model calls the production functions of `kcore::attention` (`enter`, `raise`, `quiet_return`, `published_pid`), which use the orderings the kernel
//! uses (`Relaxed` accesses and `Acquire`/`Release` on the word, a `SeqCst` fence on each side of the race: SFU3); the marks, which the kernel makes under
//! the object lock, are plain `Relaxed` accesses here, so nothing but the protocol orders them. Four mutations must be caught: `fault-attention-bump-first`,
//! `fault-attention-publish-late`, and a fence made weaker on either side (`fault-attention-weak-fence-scan`, `fault-attention-weak-fence-publish`).
//!
//! Two properties, each a store-buffering race:
//! * **A process marked after a hart's activation is noticed.** The hart activates (`enter`: publish, read the word) and then reads the mark; the marker
//!   marks and bumps. If the hart found no mark, the word it saw must differ from the word now, or the thread would run on, quietly, past the mark.
//! * **A hart that returns quietly is kicked.** The hart's lock-free return (`quiet_return`: publish, compare) races the marker's bump and scan. A hart
//!   that returned quietly on the old word was seen published by the scan and kicked, so its next trap looks.
#![cfg(loom)]

use kcore::attention::{enter, is_quiet, published_pid, quiet_return, raise, Word};
use kcore::sync::{AtomicU64, Ordering};
use loom::sync::atomic::AtomicBool;
use loom::{sync::Arc, thread};

const PID: u64 = 7;

#[test]
fn a_mark_after_the_activation_is_noticed() {
    loom::model(|| {
        let word = Arc::new(Word::new());
        let marked = Arc::new(AtomicBool::new(false));
        let (pid, seen) = (Arc::new(AtomicU64::new(0)), Arc::new(AtomicU64::new(0)));
        let marker = {
            let (word, marked, pid) = (word.clone(), marked.clone(), pid.clone());
            thread::spawn(move || {
                raise(
                    &word,
                    PID,
                    1,
                    || marked.store(true, Ordering::Relaxed),
                    |_| published_pid(&pid),
                    |_| {},
                )
            })
        };
        // the hart: publish and see the word, then look at the mark
        enter(&pid, &seen, PID, &word);
        let found = marked.load(Ordering::Relaxed);
        marker.join().unwrap();
        // the marker has finished: the mark is set. A hart that did not find it must find its word moved at the next trap.
        assert!(marked.load(Ordering::Relaxed));
        assert!(
            found || !is_quiet(&seen, &word),
            "the hart did not find the mark and would take its next trap quietly"
        );
    });
}

#[test]
fn a_hart_that_returns_quietly_is_kicked() {
    loom::model(|| {
        let word = Arc::new(Word::new());
        let pid = Arc::new(AtomicU64::new(0));
        let kicked = Arc::new(AtomicBool::new(false));
        let began_under = word.load();
        let marker = {
            let (word, pid, kicked) = (word.clone(), pid.clone(), kicked.clone());
            thread::spawn(move || {
                raise(
                    &word,
                    PID,
                    1,
                    || {},
                    |_| published_pid(&pid),
                    |_| kicked.store(true, Ordering::Relaxed),
                )
            })
        };
        let quiet = quiet_return(&pid, PID, &word, began_under);
        marker.join().unwrap();
        assert!(
            !quiet || kicked.load(Ordering::Relaxed),
            "the hart returned quietly on the old word and the marker did not kick it"
        );
    });
}
