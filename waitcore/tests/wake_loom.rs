//! SGN7: threads waiting for children against events, under every interleaving: each child is taken once, and no thread sleeps for ever
//! while there is one for it or none left, however the others wait (to take, to look only) or leave.
//! `RUSTFLAGS="--cfg loom" cargo test --release --test wake_loom`
#![cfg(loom)]

use loom::sync::atomic::{AtomicU32, Ordering};
use loom::sync::{Arc, Condvar, Mutex};
use waitcore::wake::{wake, Say};

/// What a thread waits for: `want` (0: any child), and whether it takes it.
#[derive(Clone, Copy)]
struct Ask {
    want: u32,
    takes: bool,
    /// It goes once woken, without looking (its thread is cancelled).
    leaves: bool,
}

struct Waiter {
    ask: Ask,
    word: Arc<(Mutex<u32>, Condvar)>,
}

#[derive(Default)]
struct Children {
    running: Vec<u32>,
    ended: Vec<u32>,
    waiters: Vec<Waiter>,
}

fn say(running: &[u32], ended: &[u32], a: Ask) -> Say {
    let mine = |c: &u32| a.want == 0 || *c == a.want;
    if ended.iter().any(mine) {
        Say::Found { takes: a.takes }
    } else if running.iter().any(mine) {
        Say::Wait
    } else {
        Say::None
    }
}

fn wake_all(g: &mut Children) {
    let (running, ended) = (g.running.clone(), g.ended.clone());
    wake(
        &mut g.waiters,
        |w| say(&running, &ended, w.ask),
        |w| {
            *w.word.0.lock().unwrap() = 1;
            w.word.1.notify_one();
        },
    );
}

fn waiter(table: &Mutex<Children>, ask: Ask, taken: &AtomicU32) {
    loop {
        let word = {
            let mut g = table.lock().unwrap();
            match say(&g.running, &g.ended, ask) {
                Say::None => return,
                Say::Found { takes } => {
                    if takes {
                        let at = g
                            .ended
                            .iter()
                            .position(|&c| ask.want == 0 || c == ask.want)
                            .unwrap();
                        let c = g.ended.remove(at);
                        taken.fetch_add(1 << (c * 4), Ordering::SeqCst);
                        wake_all(&mut g);
                    }
                    return;
                }
                Say::Wait => {}
            }
            let word = Arc::new((Mutex::new(0), Condvar::new()));
            g.waiters.push(Waiter {
                ask,
                word: word.clone(),
            });
            word
        };
        let mut set = word.0.lock().unwrap();
        while *set == 0 {
            set = word.1.wait(set).unwrap();
        }
        drop(set);
        if ask.leaves {
            // (what a thread that ends in its wait does)
            wake_all(&mut table.lock().unwrap());
            return;
        }
    }
}

fn run(asks: [Ask; 2], want_taken: u32) {
    let mut model = loom::model::Builder::new();
    // (three preemptions, as loom advises: unbounded, the four cases take minutes)
    model.preemption_bound = Some(3);
    model.check(move || {
        let table = Arc::new(Mutex::new(Children {
            running: vec![1, 2],
            ..Children::default()
        }));
        let taken = Arc::new(AtomicU32::new(0));
        let threads: Vec<_> = asks
            .into_iter()
            .map(|a| {
                let (t, k) = (table.clone(), taken.clone());
                loom::thread::spawn(move || waiter(&t, a, &k))
            })
            .collect();
        for c in [1, 2] {
            let mut g = table.lock().unwrap();
            g.running.retain(|&x| x != c);
            g.ended.push(c);
            wake_all(&mut g);
        }
        for t in threads {
            t.join().unwrap();
        }
        let got = taken.load(Ordering::SeqCst);
        let ends = table.lock().unwrap().ended.len() as u32;
        // (no child taken twice, none lost)
        let n = (got >> 4 & 15) + (got >> 8 & 15);
        assert!(got >> 4 & 15 <= 1 && got >> 8 & 15 <= 1);
        assert_eq!(n + ends, 2);
        assert!(n >= want_taken);
    });
}

const fn ask(want: u32, takes: bool, leaves: bool) -> Ask {
    Ask {
        want,
        takes,
        leaves,
    }
}

#[test]
fn two_takers_of_any_child_get_one_each() {
    run([ask(0, true, false), ask(0, true, false)], 2);
}

#[test]
fn one_that_waits_for_a_child_another_takes_is_woken() {
    run([ask(0, true, false), ask(1, true, false)], 1);
}

#[test]
fn one_that_only_looks_does_not_use_up_the_wake() {
    run([ask(1, false, false), ask(1, true, false)], 1);
}

#[test]
fn one_that_leaves_passes_its_wake_on() {
    run([ask(0, true, true), ask(0, true, false)], 1);
}
