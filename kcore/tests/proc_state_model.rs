//! OLF1: a process's state word under interleaved start, spawn, last-thread end, kill and teardown. The sequential model runs on the host; the
//! races run under loom (`RUSTFLAGS="--cfg loom" cargo test -p kcore --release --test proc_state_model`), with the negative control
//! `fault-spawn-unlocked` (a spawn that looks at the state without the process's lock). OLF3: a process that never ran is torn down by a worker, so
//! the side that owes the teardown pushes it; the negative control `fault-teardown-pushed-twice` pushes on the killer's and on the start's side.

use kcore::procstate::{Killed, Life, DEAD, ENDING, RUNNING};

#[cfg(not(any(loom, shuttle)))]
mod model {
    use super::*;
    use kcore::procstate::{CREATED, STARTING};

    struct Rng(u64);
    impl Rng {
        fn below(&mut self, n: u64) -> u64 {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            self.0 % n
        }
    }

    #[test]
    fn transitions_under_interleaved_operations() {
        for seed in 1..2000u64 {
            let mut r = Rng(seed.wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1);
            let l = Life::new();
            let (mut starting, mut threads, mut killed, mut commits) = (false, 0u32, false, 0);
            for _ in 0..60 {
                let before = l.state();
                match r.below(6) {
                    0 => {
                        let got = l.start_begin();
                        assert_eq!(got, before == CREATED, "one start has the process");
                        starting |= got;
                    }
                    1 if starting => {
                        starting = false;
                        if r.below(4) == 0 {
                            l.start_undo();
                        } else if l.start_commit() {
                            assert!(!killed, "no start commits after a kill");
                            commits += 1;
                            threads = 1;
                            l.set_threads(1);
                        } else {
                            assert!(killed || before != STARTING);
                        }
                    }
                    2 => {
                        if l.may_spawn() {
                            assert_eq!(before, RUNNING);
                            assert!(!killed);
                            threads += 1;
                            l.set_threads(threads);
                        }
                    }
                    3 if threads > 0 => {
                        threads -= 1;
                        l.set_threads(threads);
                        if threads == 0 {
                            assert!(l.last_thread_ended(7));
                        }
                    }
                    4 => {
                        let k = l.kill(9);
                        assert_eq!(k == Killed::NeverStarted, before == CREATED);
                        killed = true;
                    }
                    5 if before == ENDING || (before == DEAD && threads == 0) => l.teardown(),
                    _ => {}
                }
                let now = l.state();
                if before == ENDING || before == DEAD {
                    assert!(
                        now == before || now == DEAD,
                        "nothing comes back: {before} -> {now}"
                    );
                    assert!(!l.may_spawn(), "no spawn after Ending");
                }
            }
            assert!(commits <= 1, "two starts never both commit");
        }
    }
}

#[cfg(any(loom, shuttle))]
mod race {
    use super::*;
    #[cfg(loom)]
    use loom::{
        sync::{Arc, Mutex},
        thread,
    };
    #[cfg(shuttle)]
    use shuttle::{
        sync::{Arc, Mutex},
        thread,
    };

    fn explore(f: impl Fn() + Send + Sync + 'static) {
        #[cfg(loom)]
        loom::model(f);
        #[cfg(shuttle)]
        shuttle::check_random(f, 3000);
    }

    /// The process as the kernel has it: the words, and the thread set under `PROC`.
    struct Proc {
        life: Life,
        set: Mutex<Vec<u32>>,
    }

    fn running() -> Arc<Proc> {
        let life = Life::new();
        assert!(life.start_begin());
        assert!(life.start_commit());
        life.set_threads(1);
        Arc::new(Proc {
            life,
            set: Mutex::new(vec![1]),
        })
    }

    #[test]
    fn a_start_against_a_kill() {
        explore(|| {
            let p = Arc::new(Proc {
                life: Life::new(),
                set: Mutex::new(Vec::new()),
            });
            let start = {
                let p = p.clone();
                thread::spawn(move || {
                    if !p.life.start_begin() {
                        return false;
                    }
                    let mut set = p.set.lock().unwrap();
                    set.push(1);
                    let ok = p.life.start_commit();
                    if !ok {
                        set.clear();
                    }
                    ok
                })
            };
            let killed = p.life.kill(3);
            // (the kill's wake: it reads the set after its mark)
            let seen = p.set.lock().unwrap().len();
            let committed = start.join().unwrap();
            match killed {
                Killed::NeverStarted => {
                    assert!(!committed);
                    assert_eq!(p.life.state(), DEAD);
                }
                Killed::Marked => {
                    assert_eq!(p.life.killed(), Some(3));
                    if committed {
                        // (the thread is there to be woken, or its first look sees the mark)
                        assert_eq!(p.life.state(), RUNNING);
                        assert!(seen <= 1);
                    } else {
                        assert_eq!(p.life.state(), DEAD);
                    }
                }
            }
        });
    }

    /// A start that fails puts the process back: a kill racing it is never lost as a mark on a `Created` process, and the teardown is one side's alone.
    #[test]
    fn a_failed_start_against_a_kill() {
        explore(|| {
            let life = Arc::new(Life::new());
            assert!(life.start_begin());
            let start = {
                let life = life.clone();
                thread::spawn(move || life.start_undo())
            };
            let killed = life.kill(3);
            start.join().unwrap();
            let owed = life.take_owed();
            assert_eq!(life.state(), DEAD, "a killed process is never left Created");
            assert_ne!(
                killed == Killed::NeverStarted,
                owed,
                "exactly one side owes the teardown"
            );
        });
    }

    #[test]
    fn a_spawn_against_the_last_threads_end() {
        explore(|| {
            let p = running();
            let spawn = {
                let p = p.clone();
                thread::spawn(move || {
                    if cfg!(feature = "fault-spawn-unlocked") {
                        if !p.life.may_spawn() {
                            return false;
                        }
                        let mut set = p.set.lock().unwrap();
                        set.push(2);
                        p.life.set_threads(set.len() as u32);
                        true
                    } else {
                        let mut set = p.set.lock().unwrap();
                        if !p.life.may_spawn() {
                            return false;
                        }
                        set.push(2);
                        p.life.set_threads(set.len() as u32);
                        true
                    }
                })
            };
            {
                let mut set = p.set.lock().unwrap();
                set.retain(|&t| t != 1);
                p.life.set_threads(set.len() as u32);
                if set.is_empty() {
                    p.life.last_thread_ended(0);
                }
            }
            let joined = spawn.join().unwrap();
            let left = p.set.lock().unwrap().len();
            if joined {
                assert_eq!((p.life.state(), left), (RUNNING, 1));
            } else {
                assert_eq!(
                    (p.life.state(), left),
                    (ENDING, 0),
                    "no thread in an ending process"
                );
            }
            assert!(
                p.life.state() != ENDING || left == 0,
                "a spawn into an Ending process"
            );
        });
    }
    /// The teardown worker's queue as the two sides see it: how often the process was pushed to it (OLF3).
    #[cfg(loom)]
    use loom::sync::atomic::{AtomicUsize, Ordering};
    #[cfg(shuttle)]
    use shuttle::sync::atomic::{AtomicUsize, Ordering};

    /// A killer: pushes when its kill took the never-started process to `Dead`.
    fn killer(life: &Life, pushes: &AtomicUsize) {
        if life.kill(3) == Killed::NeverStarted {
            pushes.fetch_add(1, Ordering::SeqCst);
        } else if cfg!(feature = "fault-teardown-pushed-twice") && life.state() == DEAD {
            pushes.fetch_add(1, Ordering::SeqCst);
        }
    }

    /// A start that begins and fails (or is refused at its commit): pushes when the kill that met it left the teardown to it.
    fn failed_start(life: &Life, pushes: &AtomicUsize) {
        if !life.start_begin() {
            return;
        }
        life.start_undo();
        let owed = life.take_owed();
        if owed || (cfg!(feature = "fault-teardown-pushed-twice") && life.state() == DEAD) {
            pushes.fetch_add(1, Ordering::SeqCst);
        }
    }

    /// OLF3: `other` beside a killer: the killed process, which never ran, is pushed to the teardown worker exactly once, whoever wins.
    fn pushed_once_beside(other: fn(&Life, &AtomicUsize)) {
        explore(move || {
            let life = Arc::new(Life::new());
            let pushes = Arc::new(AtomicUsize::new(0));
            let second = {
                let (life, pushes) = (life.clone(), pushes.clone());
                thread::spawn(move || other(&life, &pushes))
            };
            killer(&life, &pushes);
            second.join().unwrap();
            assert_eq!(life.state(), DEAD);
            assert_eq!(pushes.load(Ordering::SeqCst), 1, "torn down exactly once");
        });
    }

    #[test]
    fn a_kill_and_a_losing_start_push_one_teardown() {
        pushed_once_beside(failed_start);
    }

    #[test]
    fn two_kills_of_a_never_started_process_push_one_teardown() {
        pushed_once_beside(killer);
    }
}
