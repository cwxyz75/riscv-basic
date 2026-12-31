//! A stream's lock against the walk of `exit` and `fflush(NULL)` (T52, OD508), under shuttle.
//!
//! A pure copy of the protocol in `libc/src/file/lock.rs` (the walk, the mark of a holder that waits for input, what a handler's calls do
//! to it) over a model of what it stands on: the PI lock with its cancellable sleep (a poke word, then the kernel's sticky interrupt),
//! and `OPEN`. The holder's handlers are calls made inside its input wait. Two things are checked on every schedule: the walk ends though
//! the holder's input never comes (a walk that sleeps on is a deadlock), and nothing is ever written to a stream while it is marked, nor
//! is a stream marked with something buffered (the walk passes a marked stream: what is buffered there is lost).
//!
//! Each [`Fault`] is one that a review or a test found in the code, or could; the model must catch every one.
//!
//! Not modelled: a release that runs a handler where none may run, `fork`, the thread ids, the first `pthread_create` of a process (the
//! C test `libc/tests/c/stdiolock.c` has those).
#![cfg(shuttle)]

use shuttle::sync::atomic::{AtomicBool, AtomicUsize, Ordering::SeqCst};
use shuttle::sync::{Arc, Condvar, Mutex};
use shuttle::thread;

const HOLDER: usize = 1;
const WALKER: usize = 2;
const OTHER: usize = 3;
const THREADS: usize = 4;

#[derive(Clone, Copy, PartialEq, Debug)]
enum Fault {
    None,
    /// A holder that starts to wait tells no queued walk.
    NoTell,
    /// The walk sleeps without looking at the mark again.
    NoLookBeforeSleep,
    /// The end of a nested input wait zeroes the count of the `flockfile` takes around it.
    NestedZeroesCount,
    /// The walk takes the holder's interrupt off and drops the poke word with it.
    DropSignal,
    /// The walk leaves the holder's interrupt pending.
    NoDrain,
    /// A handler's take gives the mark back to nobody.
    NoRemark,
    /// A take over an input wait does not lift the mark.
    NoLift,
    /// An `*_unlocked` write over an input wait does not lift the mark.
    UnlockedNoLift,
    /// `funlockfile` counts itself down before it writes, and a handler jumps out of the write.
    CountBeforeWrite,
    /// The end of a nested input wait sets the mark again without telling.
    EndInputNoTell,
    /// A `flockfile` given back by a later handler, across an input wait, leaves the wait around it unmarked.
    UnbalancedNotOwed,
    /// The end of a nested input wait leaves what is buffered, and so the wait around it unmarked.
    NoWriteOutAtEnd,
    /// A write-out writes only what was there when it looked, and the stream is marked over what a handler added meanwhile.
    WriteOutOnce,
    /// `funlockfile` counts itself down after its write without looking whether a handler in the write already has.
    CountNotLookedAgain,
    /// A wait for a lock that the thread's own handler has taken meanwhile is refused.
    RetakeRefused,
}

/// The kernel's part: who holds each stream and how often, and the sticky interrupts.
struct Kernel {
    owner: [usize; 2],
    count: [usize; 2],
    interrupt: [bool; THREADS],
    walk_over: bool,
}

struct Queued {
    thread: usize,
    stream: usize,
    woken: bool,
}

struct World {
    fault: Fault,
    kernel: Mutex<Kernel>,
    changed: Condvar,
    open: Mutex<Vec<Queued>>,
    walks: AtomicUsize,
    /// The mark: the stream's holder only waits for input.
    reading: [AtomicBool; 2],
    buffered: [AtomicUsize; 2],
    poke: [AtomicBool; THREADS],
    pending: [AtomicBool; THREADS],
    handled: AtomicBool,
    /// A handler's write lands in the next write-out, while it waits.
    append: AtomicBool,
}

#[derive(PartialEq)]
enum Got {
    Lock,
    GaveUp,
    Refused,
}

impl World {
    fn new(fault: Fault) -> Arc<World> {
        Arc::new(World {
            fault,
            kernel: Mutex::new(Kernel {
                owner: [0; 2],
                count: [0; 2],
                interrupt: [false; THREADS],
                walk_over: false,
            }),
            changed: Condvar::new(),
            open: Mutex::new(Vec::new()),
            walks: AtomicUsize::new(0),
            reading: [AtomicBool::new(false), AtomicBool::new(false)],
            buffered: [AtomicUsize::new(0), AtomicUsize::new(0)],
            poke: std::array::from_fn(|_| AtomicBool::new(false)),
            pending: std::array::from_fn(|_| AtomicBool::new(false)),
            handled: AtomicBool::new(false),
            append: AtomicBool::new(false),
        })
    }

    fn try_lock(&self, me: usize, s: usize) -> bool {
        let mut k = self.kernel.lock().unwrap();
        if k.owner[s] != 0 && k.owner[s] != me {
            return false;
        }
        k.owner[s] = me;
        k.count[s] += 1;
        true
    }

    fn unlock(&self, s: usize) {
        let mut k = self.kernel.lock().unwrap();
        k.count[s] -= 1;
        if k.count[s] == 0 {
            k.owner[s] = 0;
            self.changed.notify_all();
        }
    }

    /// `pi_lock_unless`: `handler` is what a signal that ends the sleep runs.
    fn lock_unless(
        &self,
        me: usize,
        s: usize,
        give_up: impl Fn() -> bool,
        handler: &dyn Fn(),
    ) -> Got {
        loop {
            {
                let mut k = self.kernel.lock().unwrap();
                if k.owner[s] == 0 {
                    k.owner[s] = me;
                    k.count[s] = 1;
                    return Got::Lock;
                }
                if k.owner[s] == me {
                    if self.fault == Fault::RetakeRefused {
                        return Got::Refused;
                    }
                    k.count[s] += 1;
                    return Got::Lock;
                }
            }
            if self.fault != Fault::NoLookBeforeSleep && give_up() {
                return Got::GaveUp;
            }
            // (the stub: no sleep over a posted word)
            if !self.poke[me].load(SeqCst) {
                let mut k = self.kernel.lock().unwrap();
                while k.owner[s] != 0 && !k.interrupt[me] {
                    k = self.changed.wait(k).unwrap();
                }
                if !std::mem::take(&mut k.interrupt[me]) {
                    continue;
                }
            }
            self.deliver(me, handler);
            if self.fault == Fault::NoLookBeforeSleep && give_up() {
                return Got::GaveUp;
            }
        }
    }

    fn deliver(&self, me: usize, handler: &dyn Fn()) {
        self.poke[me].store(false, SeqCst);
        if self.pending[me].swap(false, SeqCst) {
            handler();
        }
    }

    fn send_signal(&self, to: usize) {
        self.pending[to].store(true, SeqCst);
        self.poke[to].store(true, SeqCst);
        self.kernel.lock().unwrap().interrupt[to] = true;
        self.changed.notify_all();
    }

    fn tell(&self, s: usize) {
        if self.walks.load(SeqCst) == 0 {
            return;
        }
        let mut list = self.open.lock().unwrap();
        for q in list.iter_mut().filter(|q| q.stream == s) {
            q.woken = true;
            self.poke[q.thread].store(true, SeqCst);
            self.kernel.lock().unwrap().interrupt[q.thread] = true;
            self.changed.notify_all();
        }
    }

    fn mark(&self, s: usize) {
        assert_eq!(
            self.buffered[s].load(SeqCst),
            0,
            "a stream is marked with output in it"
        );
        self.reading[s].store(true, SeqCst);
        if self.fault != Fault::NoTell {
            self.tell(s);
        }
    }

    fn write(&self, s: usize) {
        assert!(
            !self.reading[s].load(SeqCst),
            "a marked stream is written to"
        );
        self.buffered[s].fetch_add(1, SeqCst);
    }

    fn write_out(&self, s: usize) {
        loop {
            let n = self.buffered[s].load(SeqCst);
            if n == 0 {
                return;
            }
            if self.append.swap(false, SeqCst) {
                self.write(s);
            }
            self.buffered[s].fetch_sub(n, SeqCst);
            if self.fault == Fault::WriteOutOnce {
                return;
            }
        }
    }

    /// `walk_flush` of one stream.
    fn walk(&self, s: usize, handler: &dyn Fn()) {
        if self.buffered[s].load(SeqCst) == 0 {
            return;
        }
        if !self.try_lock(WALKER, s) {
            if self.reading[s].load(SeqCst) {
                return;
            }
            self.open.lock().unwrap().push(Queued {
                thread: WALKER,
                stream: s,
                woken: false,
            });
            self.walks.fetch_add(1, SeqCst);
            let got = self.lock_unless(WALKER, s, || self.reading[s].load(SeqCst), handler);
            let woken = {
                let mut list = self.open.lock().unwrap();
                let at = list.iter().position(|q| q.thread == WALKER).unwrap();
                self.walks.fetch_sub(1, SeqCst);
                list.remove(at).woken
            };
            if woken && self.fault != Fault::NoDrain {
                self.kernel.lock().unwrap().interrupt[WALKER] = false;
                // (`sig::owed`: the look clears the word, and puts it back over what is pending)
                self.poke[WALKER].store(false, SeqCst);
                if self.pending[WALKER].load(SeqCst) && self.fault != Fault::DropSignal {
                    self.poke[WALKER].store(true, SeqCst);
                }
            }
            match got {
                Got::GaveUp => return,
                Got::Refused => panic!("the walk was refused a stream it may wait for"),
                Got::Lock => {}
            }
        }
        self.write_out(s);
        self.unlock(s);
    }
}

/// An input wait's record: what `reading` and `lifted` were before it.
struct Input {
    was: bool,
    lifted: usize,
}

/// The holder's side of one stream: its records and its `flockfile` count.
struct Holder<'a> {
    w: &'a World,
    s: usize,
    lifted: usize,
    inputs: Vec<Input>,
    /// A handler gives a take back inside the next write that `funlockfile` makes.
    gives_back_in_write: bool,
}

impl<'a> Holder<'a> {
    fn new(w: &'a World) -> Holder<'a> {
        Holder {
            w,
            s: 0,
            lifted: 0,
            inputs: Vec::new(),
            gives_back_in_write: false,
        }
    }

    /// A locked call: its take, `body`, and its return.
    fn call(&mut self, body: impl FnOnce(&mut Self)) {
        let (w, s) = (self.w, self.s);
        assert!(w.lock_unless(HOLDER, s, || false, &|| {}) == Got::Lock);
        let was = w.reading[s].load(SeqCst);
        if was && w.fault != Fault::NoLift {
            w.reading[s].store(false, SeqCst);
        }
        body(self);
        if was {
            w.write_out(s);
            if w.fault != Fault::NoRemark {
                w.mark(s);
            }
        }
        w.unlock(s);
    }

    fn put(&mut self) {
        self.call(|h| h.w.write(h.s));
    }

    fn put_unlocked(&mut self) {
        let (w, s) = (self.w, self.s);
        let over = w.reading[s].load(SeqCst) && w.fault != Fault::UnlockedNoLift;
        if over {
            w.reading[s].store(false, SeqCst);
        }
        w.write(s);
        if over {
            w.write_out(s);
            w.mark(s);
        }
    }

    fn flockfile(&mut self) {
        let (w, s) = (self.w, self.s);
        assert!(w.lock_unless(HOLDER, s, || false, &|| {}) == Got::Lock);
        if self.lifted != 0 || w.reading[s].load(SeqCst) {
            self.lifted += 1;
            w.reading[s].store(false, SeqCst);
        }
    }

    /// `jumps`: a handler jumps out of the write, back to before this call, which is then made again.
    fn funlockfile(&mut self, jumps: bool) {
        let (w, s) = (self.w, self.s);
        match self.lifted {
            0 => {
                if w.fault != Fault::UnbalancedNotOwed {
                    if let Some(r) = self.inputs.iter_mut().rev().find(|r| r.lifted != 0) {
                        r.lifted -= 1;
                        if r.lifted == 0 {
                            r.was = true;
                        }
                    }
                }
            }
            1 => {
                if w.fault == Fault::CountBeforeWrite {
                    self.lifted = 0;
                }
                if jumps {
                    return self.funlockfile(false);
                }
                w.write_out(s);
                if std::mem::take(&mut self.gives_back_in_write) {
                    self.funlockfile(false);
                }
                if self.lifted != 0 || w.fault == Fault::CountNotLookedAgain {
                    self.lifted = self.lifted.checked_sub(1).expect("a take is counted twice");
                    if self.lifted == 0 {
                        w.mark(s);
                    }
                }
            }
            _ => self.lifted -= 1,
        }
        w.unlock(s);
    }

    /// A call that waits for input: `handlers` run in the wait; the input of an outermost wait never comes before the walk is over.
    fn input_wait(&mut self, handlers: impl FnOnce(&mut Self)) {
        let (w, s) = (self.w, self.s);
        // (an input call writes out before it waits)
        w.write_out(s);
        let was = w.reading[s].load(SeqCst);
        let lifted = std::mem::take(&mut self.lifted);
        self.inputs.push(Input { was, lifted });
        w.mark(s);
        handlers(self);
        if self.inputs.len() == 1 {
            let mut k = w.kernel.lock().unwrap();
            while !k.walk_over {
                k = w.changed.wait(k).unwrap();
            }
        }
        let r = self.inputs.pop().unwrap();
        self.lifted = if w.fault == Fault::NestedZeroesCount && !r.was {
            0
        } else {
            r.lifted
        };
        if r.was && w.fault != Fault::NoWriteOutAtEnd {
            w.write_out(s);
        }
        if r.was && w.buffered[s].load(SeqCst) == 0 {
            if w.fault == Fault::EndInputNoTell {
                w.reading[s].store(true, SeqCst);
            } else {
                w.mark(s);
            }
        } else {
            w.reading[s].store(false, SeqCst);
        }
    }
}

/// The holder runs `script` with a byte already buffered; the walk runs against it.
fn against_the_walk(fault: Fault, script: fn(&mut Holder)) {
    let w = World::new(fault);
    w.buffered[0].store(1, SeqCst);
    let h = w.clone();
    let holder = thread::spawn(move || script(&mut Holder::new(&h)));
    let walker = {
        let w = w.clone();
        thread::spawn(move || {
            w.walk(0, &|| {});
            assert!(
                !w.kernel.lock().unwrap().interrupt[WALKER],
                "an interrupt is left for the walk's next wait"
            );
            w.kernel.lock().unwrap().walk_over = true;
            w.changed.notify_all();
        })
    };
    walker.join().unwrap();
    holder.join().unwrap();
}

/// A call that holds the stream, then waits for input.
fn holds_then_reads(h: &mut Holder) {
    h.call(|h| h.input_wait(|_| {}));
}

/// The same by `flockfile` and an `*_unlocked` read.
fn flocks_then_reads(h: &mut Holder) {
    h.flockfile();
    h.input_wait(|_| {});
    h.funlockfile(false);
}

/// A handler over an input wait writes with a locked call, and with an unlocked one.
fn a_handler_writes(h: &mut Holder) {
    h.call(|h| {
        h.input_wait(|h| {
            h.put();
            h.put_unlocked();
        })
    });
}

/// A handler holds the stream, waits for input itself, writes and gives the stream back.
fn a_handler_holds_and_reads(h: &mut Holder) {
    h.call(|h| {
        h.input_wait(|h| {
            h.flockfile();
            h.input_wait(|_| {});
            h.put();
            h.funlockfile(false);
        })
    });
}

/// The same with a jump out of the write that `funlockfile` makes.
fn a_jump_out_of_the_give_back(h: &mut Holder) {
    h.call(|h| {
        h.input_wait(|h| {
            h.flockfile();
            h.put();
            h.funlockfile(true);
        })
    });
}

/// A nested handler's nested handler returns holding the stream.
fn a_nested_wait_ends_under_flockfile(h: &mut Holder) {
    h.call(|h| h.input_wait(|h| h.input_wait(|h| h.flockfile())));
}

/// One handler takes the stream, a later one over a nested wait gives it back.
fn taken_and_given_back_by_two(h: &mut Holder) {
    h.call(|h| {
        h.input_wait(|h| {
            h.flockfile();
            h.input_wait(|h| h.funlockfile(false));
        })
    });
}

/// A read inside a handler ends with output buffered, under a `flockfile` that its own handler kept; a later handler writes.
fn a_nested_wait_ends_with_output(h: &mut Holder) {
    h.call(|h| {
        h.input_wait(|h| {
            h.input_wait(|h| {
                h.flockfile();
                h.put_unlocked();
            });
            h.funlockfile(false);
            h.put();
        })
    });
}

/// A handler writes over an input wait, and another writes while that is written out.
fn a_write_lands_in_a_write_out(h: &mut Holder) {
    h.call(|h| {
        h.input_wait(|h| {
            h.w.append.store(true, SeqCst);
            h.put_unlocked();
        })
    });
}

/// A handler gives back its take, and a handler in that write gives back the program's.
fn a_take_is_given_back_inside_a_give_back(h: &mut Holder) {
    h.flockfile();
    h.input_wait(|h| {
        h.flockfile();
        h.put_unlocked();
        h.gives_back_in_write = true;
        h.funlockfile(false);
    });
}

/// Two streams: a woken walk gets a signal, and the holder of the second stream waits for its handler.
fn a_signal_at_a_woken_walk(fault: Fault) {
    let w = World::new(fault);
    w.buffered[0].store(1, SeqCst);
    w.buffered[1].store(1, SeqCst);
    // (the second stream is held before the walk starts)
    assert!(w.try_lock(OTHER, 1));
    let other = {
        let w = w.clone();
        thread::spawn(move || {
            let mut k = w.kernel.lock().unwrap();
            while !w.handled.load(SeqCst) {
                k = w.changed.wait(k).unwrap();
            }
            drop(k);
            w.write_out(1);
            w.unlock(1);
        })
    };
    let holder = {
        let w = w.clone();
        thread::spawn(move || holds_then_reads(&mut Holder::new(&w)))
    };
    let sender = {
        let w = w.clone();
        thread::spawn(move || w.send_signal(WALKER))
    };
    let walker = {
        let w = w.clone();
        thread::spawn(move || {
            let handler = || {
                let _k = w.kernel.lock().unwrap();
                w.handled.store(true, SeqCst);
                w.changed.notify_all();
            };
            w.walk(0, &handler);
            w.walk(1, &handler);
            // (the way out of the library)
            w.deliver(WALKER, &handler);
            w.kernel.lock().unwrap().walk_over = true;
            w.changed.notify_all();
        })
    };
    for t in [walker, holder, other, sender] {
        t.join().unwrap();
    }
}

/// A handler on the walk's thread takes the stream the walk waits for, and returns holding it.
fn a_walk_whose_handler_takes_the_stream(fault: Fault) {
    let w = World::new(fault);
    w.buffered[0].store(1, SeqCst);
    assert!(w.try_lock(OTHER, 0));
    let other = {
        let w = w.clone();
        thread::spawn(move || {
            w.write_out(0);
            w.unlock(0);
        })
    };
    let sender = {
        let w = w.clone();
        thread::spawn(move || w.send_signal(WALKER))
    };
    let walker = {
        let w = w.clone();
        thread::spawn(move || {
            w.walk(0, &|| {
                assert!(w.lock_unless(WALKER, 0, || false, &|| {}) == Got::Lock);
            });
        })
    };
    for t in [walker, other, sender] {
        t.join().unwrap();
    }
}

/// Schedules of each kind per run: the rarest planted fault (`EndInputNoTell`) needs the walk to queue in one short window.
const SCHEDULES: usize = 30_000;

fn explore(run: impl Fn() + Send + Sync + Clone + 'static) {
    shuttle::check_random(run.clone(), SCHEDULES);
    shuttle::check_pct(run, SCHEDULES, 3);
}

fn caught(run: impl Fn() + Send + Sync + Clone + 'static) -> bool {
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(move || explore(run))).is_err()
}

const SCRIPTS: [fn(&mut Holder); 10] = [
    a_take_is_given_back_inside_a_give_back,
    a_nested_wait_ends_with_output,
    a_write_lands_in_a_write_out,
    holds_then_reads,
    flocks_then_reads,
    a_handler_writes,
    a_handler_holds_and_reads,
    a_jump_out_of_the_give_back,
    a_nested_wait_ends_under_flockfile,
    taken_and_given_back_by_two,
];

#[test]
fn the_walk_ends_and_passes_no_output() {
    for script in SCRIPTS {
        explore(move || against_the_walk(Fault::None, script));
    }
}

#[test]
fn a_woken_walk_loses_no_signal() {
    explore(|| a_signal_at_a_woken_walk(Fault::None));
}

#[test]
fn a_walk_takes_a_stream_its_own_handler_holds() {
    explore(|| a_walk_whose_handler_takes_the_stream(Fault::None));
}

#[test]
fn every_planted_fault_is_caught() {
    for (fault, script) in [
        (Fault::NoTell, holds_then_reads as fn(&mut Holder)),
        (Fault::NoLookBeforeSleep, holds_then_reads),
        (Fault::NestedZeroesCount, a_handler_holds_and_reads),
        (Fault::NoDrain, holds_then_reads),
        (Fault::NoRemark, a_handler_writes),
        (Fault::NoLift, a_handler_writes),
        (Fault::UnlockedNoLift, a_handler_writes),
        (Fault::CountBeforeWrite, a_jump_out_of_the_give_back),
        (Fault::EndInputNoTell, a_nested_wait_ends_under_flockfile),
        (Fault::UnbalancedNotOwed, taken_and_given_back_by_two),
        (Fault::NoWriteOutAtEnd, a_nested_wait_ends_with_output),
        (Fault::WriteOutOnce, a_write_lands_in_a_write_out),
        (
            Fault::CountNotLookedAgain,
            a_take_is_given_back_inside_a_give_back,
        ),
    ] {
        assert!(
            caught(move || against_the_walk(fault, script)),
            "{fault:?} was not caught"
        );
    }
    assert!(
        caught(|| a_signal_at_a_woken_walk(Fault::DropSignal)),
        "DropSignal was not caught"
    );
    assert!(
        caught(|| a_walk_whose_handler_takes_the_stream(Fault::RetakeRefused)),
        "RetakeRefused was not caught"
    );
}
