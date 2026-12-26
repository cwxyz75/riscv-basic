//! SC1b: `setsockopt` racing `connect` on one descriptor leaves the stack with the last accepted value (the invariant of `sockshim::optsync`). The library's
//! lock is never held across a call to the stack, so each step below is one atomic hold of the lock or one call to the stack; every interleaving of the steps of
//! the actors is run, against a model stack that applies calls in the order they are made to it.
use sockshim::optsync::*;

#[derive(Clone, Copy, Default)]
struct Copy_ {
    nodelay: u32,
    gen: u64,
    has_ep: bool,
}
impl Stored for Copy_ {
    fn value(&self, _o: Opt) -> u32 {
        self.nodelay
    }
    fn generation(&self) -> u64 {
        self.gen
    }
    fn set_generation(&mut self, g: u64) {
        self.gen = g;
    }
}

#[derive(Clone, Copy, Default)]
struct World {
    copy: Copy_,
    stack: u32,
    /// the value the stack was begun with (a connect's `begin_connect`)
    began: bool,
}

#[derive(Clone, Copy)]
enum Actor {
    /// `setsockopt(v)`: step 0 stores and reads the endpoint under the lock, 1 tells (when there is one), 2 checks, repeating from 1.
    Set {
        v: u32,
        step: u8,
        g: u64,
        sent: u32,
        tell: bool,
    },
    /// `connect`: 0 reads the copy under the lock, 1 begins (the stack has the value read), 2 attaches, 3 checks the generation, 4 sends again, 5 done.
    Connect {
        step: u8,
        g0: u64,
        v0: u32,
        resend: bool,
        g: u64,
        sent: u32,
    },
}

/// One atomic step of actor `a` (`naive`: the old protocol, a store and a call with no check and no resend); false when it is done.
fn step(w: &mut World, a: &mut Actor, naive: bool) -> bool {
    match a {
        Actor::Set {
            v,
            step,
            g,
            sent,
            tell,
        } => match *step {
            0 => {
                w.copy.nodelay = *v;
                *g = bump(&mut w.copy);
                *tell = w.copy.has_ep;
                *step = if *tell { 1 } else { 9 };
                true
            }
            1 => {
                let (gg, val) = read(&w.copy, Opt::NoDelay);
                *g = gg;
                *sent = val;
                if naive {
                    *sent = *v;
                }
                w.stack = *sent;
                *step = if naive { 9 } else { 2 };
                true
            }
            2 => {
                if unchanged(&w.copy, *g) {
                    *step = 9;
                } else {
                    *step = 1;
                }
                true
            }
            _ => false,
        },
        Actor::Connect {
            step,
            g0,
            v0,
            resend,
            g,
            sent,
        } => match *step {
            0 => {
                let (gg, val) = read(&w.copy, Opt::NoDelay);
                *g0 = gg;
                *v0 = val;
                *step = 1;
                true
            }
            1 => {
                w.stack = *v0;
                w.began = true;
                *step = 2;
                true
            }
            2 => {
                w.copy.has_ep = true;
                *step = if naive { 9 } else { 3 };
                true
            }
            3 => {
                *resend = !unchanged(&w.copy, *g0);
                *step = if *resend { 4 } else { 9 };
                true
            }
            4 => {
                let (gg, val) = read(&w.copy, Opt::NoDelay);
                *g = gg;
                *sent = val;
                w.stack = val;
                *step = 5;
                true
            }
            5 => {
                // (the same loop as a `setsockopt`'s: until no store overlapped the call)
                *step = if unchanged(&w.copy, *g) { 9 } else { 4 };
                true
            }
            _ => false,
        },
    }
}

/// Runs every interleaving of the actors; returns how many ended with the stack differing from the copy.
fn explore(w: World, actors: Vec<Actor>, naive: bool, runs: &mut u32) -> u32 {
    let mut any = false;
    let mut bad = 0;
    for i in 0..actors.len() {
        let (mut w2, mut a2) = (w, actors.clone());
        if step(&mut w2, &mut a2[i], naive) {
            any = true;
            bad += explore(w2, a2, naive, runs);
        }
    }
    if !any {
        *runs += 1;
        // (the stack must hold the copy's value once all have returned; a connect that never began has no stack value to compare)
        if w.began || w.copy.has_ep {
            return u32::from(w.stack != w.copy.nodelay);
        }
    }
    bad
}

fn world() -> World {
    World::default()
}

/// A socket whose endpoint is already attached: two `setsockopt`s race each other.
fn attached() -> World {
    let mut w = World::default();
    w.copy.has_ep = true;
    w
}

#[test]
fn a_setsockopt_racing_a_connect_leaves_the_stack_with_the_last_value() {
    let c = Actor::Connect {
        step: 0,
        g0: 0,
        v0: 0,
        resend: false,
        g: 0,
        sent: 0,
    };
    let s1 = Actor::Set {
        v: 1,
        step: 0,
        g: 0,
        sent: 0,
        tell: false,
    };
    let s0 = Actor::Set {
        v: 0,
        step: 0,
        g: 0,
        sent: 0,
        tell: false,
    };
    let mut runs = 0;
    assert_eq!(explore(world(), vec![c, s1], false, &mut runs), 0);
    assert_eq!(explore(world(), vec![c, s0, s1], false, &mut runs), 0);
    assert_eq!(explore(attached(), vec![s1, s0], false, &mut runs), 0);
    assert_eq!(explore(attached(), vec![s1, s0, s1], false, &mut runs), 0);
    assert!(runs > 100, "{runs} interleavings");
    // (a connect before which a setsockopt has already stored)
    let mut w = world();
    w.copy.nodelay = 1;
    w.copy.gen = 1;
    assert_eq!(explore(w, vec![c, s0], false, &mut runs), 0);
}

#[test]
fn the_old_protocol_loses_an_option_in_some_interleaving() {
    // (the negative control: a store and a call with no check, and a connect that does not send again, is what the library did before SC1b)
    let c = Actor::Connect {
        step: 0,
        g0: 0,
        v0: 0,
        resend: false,
        g: 0,
        sent: 0,
    };
    let s1 = Actor::Set {
        v: 1,
        step: 0,
        g: 0,
        sent: 0,
        tell: false,
    };
    let s0 = Actor::Set {
        v: 0,
        step: 0,
        g: 0,
        sent: 0,
        tell: false,
    };
    let mut runs = 0;
    assert!(explore(world(), vec![c, s1], true, &mut runs) > 0);
    assert!(explore(attached(), vec![s1, s0], true, &mut runs) > 0);
}

#[test]
fn converge_calls_again_only_for_a_store_that_overlapped_the_call() {
    use core::cell::Cell;
    let gen = Cell::new(1u64);
    let val = Cell::new(5u32);
    let calls = Cell::new(0);
    let r: Result<(), ()> = converge(
        || (gen.get(), val.get()),
        |g| gen.get() == g,
        |v| {
            calls.set(calls.get() + 1);
            if calls.get() == 1 {
                // (another setsockopt stores during the first call)
                val.set(9);
                gen.set(2);
            }
            assert!(v == 5 || v == 9);
            Ok(())
        },
    );
    assert_eq!(r, Ok(()));
    assert_eq!(calls.get(), 2);
    // a refusal ends it
    let r: Result<(), u8> = converge(|| (0, 0), |_| true, |_| Err(7));
    assert_eq!(r, Err(7));
}
