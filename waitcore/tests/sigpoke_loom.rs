//! SGN4: a signal against its target's own steps (loom): the check before a sleep, the library's depth, a mask change and the thread's exit. Each
//! signal is delivered once or stays pending, and no sleep misses one. The negative control sleeps without the stub's look at the poke word.
//!
//! `RUSTFLAGS="--cfg loom" cargo test -p waitcore --release --test sigpoke_loom`
#![cfg(loom)]

use loom::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use loom::sync::{Arc, Condvar, Mutex};
use loom::thread;
use waitcore::sigpoke::{self, Resolve};

const A: u64 = 1;
const B: u64 = 2;

/// The kernel's sticky interrupt flag (`thread_interrupt`): a sleep ends for it, and any blocking call of the target's takes it.
struct Kernel {
    flag: Mutex<bool>,
    woken: Condvar,
}

impl Kernel {
    fn interrupt(&self) {
        *self.flag.lock().unwrap() = true;
        self.woken.notify_one();
    }

    /// A wait of the library's own on the way to the sleep (a contended lock): it takes the flag, and looks at nothing.
    fn internal_wait(&self) {
        *self.flag.lock().unwrap() = false;
    }

    fn sleep(&self) {
        let mut f = self.flag.lock().unwrap();
        while !*f {
            f = self.woken.wait(f).unwrap();
        }
        *f = false;
    }
}

struct Target {
    poke: AtomicU32,
    pending: AtomicU64,
    mask: AtomicU64,
    taken: AtomicU64,
    kernel: Kernel,
}

impl Target {
    fn new() -> Arc<Target> {
        Arc::new(Target {
            poke: AtomicU32::new(0),
            pending: AtomicU64::new(0),
            mask: AtomicU64::new(0),
            taken: AtomicU64::new(0),
            kernel: Kernel {
                flag: Mutex::new(false),
                woken: Condvar::new(),
            },
        })
    }

    fn send(&self, sig: u64) {
        sigpoke::post(&self.pending, &self.poke, sig);
        self.kernel.interrupt();
    }

    /// Take what is open, once each.
    fn deliver(&self) {
        let open = sigpoke::look(&self.poke, &self.pending, self.mask.load(Ordering::SeqCst));
        let got = self.pending.fetch_and(!open, Ordering::SeqCst) & open;
        let before = self.taken.fetch_or(got, Ordering::SeqCst);
        assert_eq!(before & got, 0, "a signal delivered twice");
    }

    /// Wait until `want` has been taken: look, make a wait of the library's own, then sleep through the stub.
    fn wait_for(&self, want: u64, stub: bool) {
        loop {
            self.deliver();
            if self.taken.load(Ordering::SeqCst) & want == want {
                return;
            }
            self.kernel.internal_wait();
            if !stub || sigpoke::stub_sleeps(&self.poke) {
                self.kernel.sleep();
            }
        }
    }
}

fn model(f: impl Fn() + Sync + Send + 'static) {
    let mut b = loom::model::Builder::new();
    b.preemption_bound = Some(3);
    b.check(f);
}

fn two_senders(stub: bool) {
    let t = Target::new();
    let senders: Vec<_> = [A, B]
        .into_iter()
        .map(|s| {
            let t = t.clone();
            thread::spawn(move || t.send(s))
        })
        .collect();
    t.wait_for(A | B, stub);
    for s in senders {
        s.join().unwrap();
    }
    assert_eq!(t.pending.load(Ordering::SeqCst), 0);
}

#[test]
fn a_signal_between_the_check_and_the_sleep_is_not_lost() {
    model(|| two_senders(true));
}

#[test]
#[ignore = "a negative control (os-models)"]
fn neg_a_sleep_without_the_stub_check_loses_a_signal() {
    model(|| two_senders(false));
}

/// A mask change while a signal is sent: it is taken or it stays pending, and once unblocked it is taken.
#[test]
fn a_mask_change_loses_nothing() {
    model(|| {
        let t = Target::new();
        let s = {
            let t = t.clone();
            thread::spawn(move || t.send(A))
        };
        t.mask.store(A, Ordering::SeqCst);
        t.deliver();
        t.mask.store(0, Ordering::SeqCst);
        t.deliver();
        s.join().unwrap();
        let (taken, left) = (
            t.taken.load(Ordering::SeqCst),
            t.pending.load(Ordering::SeqCst),
        );
        assert_eq!(taken ^ left, A, "delivered once or pending");
    });
}

/// The stop of a thread for a signal against the thread's depth: whoever resolves the stop delivers at depth 0 or leaves the signal to the
/// target's way out, and a send that finds the stop pending is seen by whoever resolves it.
#[test]
fn a_stop_against_the_depth_delivers_once() {
    model(|| {
        let depth = Arc::new(AtomicU32::new(1));
        let stop = Arc::new(AtomicU64::new(0));
        let t = Target::new();
        // (the target is stopped while the resolver reads it: the lock is the CPU it does not have)
        let cpu = Arc::new(Mutex::new(()));
        let sender = {
            let (t, stop, depth, cpu) = (t.clone(), stop.clone(), depth.clone(), cpu.clone());
            thread::spawn(move || {
                sigpoke::post(&t.pending, &t.poke, A);
                if sigpoke::claim_stop(&stop) {
                    let _stopped = cpu.lock().unwrap();
                    sigpoke::release_stop(&stop);
                    if sigpoke::at_stop(depth.load(Ordering::SeqCst), 0) == Resolve::Deliver {
                        t.deliver();
                    }
                }
            })
        };
        {
            let _running = cpu.lock().unwrap();
            // the way out of the outermost entry
            if depth.fetch_sub(1, Ordering::SeqCst) == 1 {
                t.deliver();
            }
        }
        sender.join().unwrap();
        assert_eq!(t.taken.load(Ordering::SeqCst), A);
    });
}

/// Two sends to a stopped-for thread: one claims the stop and resolves it, the other finds it pending. The resolver lets go of the stop
/// before it looks, so what the other posted is seen, or the other claims a stop of its own.
#[test]
fn a_send_that_finds_the_stop_pending_is_seen() {
    model(|| {
        let stop = Arc::new(AtomicU64::new(0));
        let t = Target::new();
        // (a thread is stopped once: its resolvers follow one another)
        let cpu = Arc::new(Mutex::new(()));
        let senders: Vec<_> = [A, B]
            .into_iter()
            .map(|sig| {
                let (t, stop, cpu) = (t.clone(), stop.clone(), cpu.clone());
                thread::spawn(move || {
                    sigpoke::post(&t.pending, &t.poke, sig);
                    if sigpoke::claim_stop(&stop) {
                        let _stopped = cpu.lock().unwrap();
                        assert!(sigpoke::release_stop(&stop));
                        t.deliver();
                    }
                })
            })
            .collect();
        for s in senders {
            s.join().unwrap();
        }
        assert_eq!(t.taken.load(Ordering::SeqCst), A | B);
    });
}

/// A thread that ends while a signal for the process is on its way to it: the signal is taken by it, or stays pending for the process.
#[test]
fn an_exit_leaves_the_signal_pending() {
    model(|| {
        let t = Target::new();
        let gone = Arc::new(Mutex::new(false));
        let process = Arc::new(AtomicU64::new(0));
        let sender = {
            let (t, gone, process) = (t.clone(), gone.clone(), process.clone());
            thread::spawn(move || {
                // (the table's lock: the signal is the process's, and the target is only told)
                let g = gone.lock().unwrap();
                process.fetch_or(A, Ordering::SeqCst);
                if !*g {
                    t.poke.swap(1, Ordering::SeqCst);
                    t.kernel.interrupt();
                }
            })
        };
        let mut taken = 0;
        {
            let mut g = gone.lock().unwrap();
            taken |= process.fetch_and(0, Ordering::SeqCst);
            *g = true;
        }
        sender.join().unwrap();
        assert_eq!(taken ^ process.load(Ordering::SeqCst), A);
    });
}

/// A record whose stop word a resolver that holds nothing reads: its first thread is stopped, ends, and the record serves a second whose
/// stop is asked for and not yet made. A late report of the first must not take the second's stop. `generations`: whether the resolver
/// takes only the word it looked at.
fn a_late_report(generations: bool) {
    let stop = Arc::new(AtomicU64::new(0));
    // (which of the two threads is stopped)
    let first = Arc::new(AtomicU32::new(0));
    let resolver = {
        let (stop, first) = (stop.clone(), first.clone());
        thread::spawn(move || {
            let Some(word) = sigpoke::armed_stop(&stop, 0, 16) else {
                return;
            };
            if first.load(Ordering::SeqCst) == 0 {
                return;
            }
            let taken = if generations {
                sigpoke::take_stop(&stop, word).then_some(word)
            } else {
                let now = stop.load(Ordering::SeqCst);
                sigpoke::release_stop(&stop).then_some(now)
            };
            if let Some(taken) = taken {
                assert_eq!(
                    sigpoke::generation(taken),
                    sigpoke::generation(word),
                    "the stop of a thread not seen to be stopped was taken"
                );
            }
        })
    };
    assert!(sigpoke::claim_stop(&stop));
    first.store(1, Ordering::SeqCst);
    sigpoke::arm_stop(&stop);
    // (the thread's end takes the stop back, and the record is another's)
    sigpoke::release_stop(&stop);
    first.store(0, Ordering::SeqCst);
    sigpoke::retire_stop(&stop);
    assert!(sigpoke::claim_stop(&stop));
    sigpoke::arm_stop(&stop);
    resolver.join().unwrap();
}

#[test]
fn a_late_report_takes_no_other_threads_stop() {
    model(|| a_late_report(true));
}

#[test]
#[ignore = "a negative control (os-models)"]
fn neg_a_release_without_the_generation_takes_another_threads_stop() {
    model(|| a_late_report(false));
}

/// A look, then a call to a server that looks too (and runs nothing, as under `DRAIN`) before the sleep, the sender anywhere: between
/// `post`'s two writes included, where the first look has seen the signal and the word is not yet set. `kept`: the call is inside
/// [`sigpoke::keeping`]; without it a signal the call's look clears the word of is slept past, which loom reports as a deadlock. A blocked
/// signal is the same: what the look reads is not asked.
fn a_call_between_a_look_and_a_sleep(kept: bool) {
    model(move || {
        let t = Target::new();
        let sender = {
            let t = t.clone();
            thread::spawn(move || {
                sigpoke::post(&t.pending, &t.poke, A);
                t.kernel.interrupt();
            })
        };
        let used = AtomicU32::new(0);
        sigpoke::clear(&t.poke, &used);
        if t.pending.load(Ordering::SeqCst) == 0 {
            let call = || {
                sigpoke::clear(&t.poke, &used);
                t.kernel.internal_wait();
            };
            if kept {
                sigpoke::keeping(&t.poke, &used, call);
            } else {
                call();
            }
            if sigpoke::stub_sleeps(&t.poke) {
                t.kernel.sleep();
            }
        }
        sender.join().unwrap();
    });
}

#[test]
fn a_call_between_a_look_and_a_sleep_uses_up_no_wake() {
    a_call_between_a_look_and_a_sleep(true);
}

#[test]
#[ignore = "a negative control (os-models)"]
fn neg_a_call_that_keeps_no_word_loses_a_signal() {
    a_call_between_a_look_and_a_sleep(false);
}
