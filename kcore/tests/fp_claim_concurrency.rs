//! T188: the per-hart claim cells of the FP and vector units under the concurrency checkers. Run with
//!   RUSTFLAGS="--cfg loom"    cargo test -p kcore --release --test fp_claim_concurrency
//!   RUSTFLAGS="--cfg shuttle" cargo test -p kcore --release --test fp_claim_concurrency
//! (`make os-test` does both). Without either cfg this file is empty.
//!
//! Hart 0 runs thread T and reads its own cells without a lock (`light_target`, `quiet_return`). Hart 1, holding only thread U's own lock (OLF2: no lock
//! covers two threads),
//! takes over thread U, which held hart 0's claim before T was loaded there (the `clear(old)` of `claim`, guarded by `claim(old) == tid`). Hart 0
//! loads T and claims (`set`). Asserted, over every interleaving: until T's claim is set hart 0 never gets a save address and
//! never a quiet return; once set, it gets exactly T's own address and a quiet return, whatever hart 1 does next.
//!
//! Mutations (by hand, `kcore/src/fp.rs`): `light_target` without the `claim == tid` compare returns U's address before T's claim (first assert);
//! `claim` without the `== tid` guard on the old hart wipes T's claim after the set (second assert).
//!
//! OSP4 part 3, `quiet_claim_races_a_locked_takeover`: hart 0 returns T to user mode with no lock (`claim_quiet`) while hart 1, under U's lock, takes over
//! U, which hart 0 claimed before. Asserted: T's claim on hart 0 stands, whatever the order. Mutation: this file's `clear_if` as a load then a store (the
//! trait's default, not one compare-and-swap) wipes T's claim when hart 1 compares before hart 0 sets and clears after.
//!
//! OLF2, `a_save_into_a_claimed_buffer_races_the_thread_ending`: hart 0 saves into the buffer of the thread its unit holds, under that thread's own lock and
//! only while its claim still names the thread, while hart 1 ends the thread (`retire`). Asserted: a claim read under the thread's lock always names the
//! thread's live box. Negative control: the feature `fault-fp-free-before-unclaim` makes `retire` take the box out before it drops the claim.
#![cfg(any(loom, shuttle))]

use kcore::fp::{
    claim, claim_quiet, light_target, quiet_return, retire, ClaimCells, FpHart, Held, Lazy,
    StateUnit, Tokens, UnitThread,
};
use kcore::sync::{AtomicU64, AtomicUsize, Ordering};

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

/// A thread record with its spare block made, as the kernel makes it with the thread (T388).
fn fresh() -> UnitThread<u8> {
    UnitThread::<u8>::with_spare(kcore::fbox::FBox::try_new(0).unwrap())
}

/// A register file with nothing in it: only the bookkeeping is under test.
struct Dummy;
impl StateUnit for Dummy {
    type Regs = u8;
    fn save(&mut self) -> u8 {
        0
    }
    fn load(&mut self, _: &u8) {}
}

struct Cells {
    claim: [AtomicU64; 2],
    buf: [AtomicUsize; 2],
}

impl ClaimCells for Cells {
    fn claim(&self, hart: usize) -> u64 {
        self.claim[hart].load(Ordering::Acquire)
    }
    fn buf(&self, hart: usize) -> usize {
        self.buf[hart].load(Ordering::Acquire)
    }
    fn set(&self, hart: usize, tid: u64, buf: usize) {
        self.buf[hart].store(buf, Ordering::Release);
        // (a swap, as the kernel's: with a plain store loom lets a racing `clear_if` compare-and-swap read the claim's old value after the store)
        let _ = self.claim[hart].swap(tid, Ordering::AcqRel);
    }
    fn clear(&self, hart: usize) {
        self.claim[hart].store(0, Ordering::Release);
        self.buf[hart].store(0, Ordering::Release);
    }
    fn harts(&self) -> usize {
        2
    }
    // (as the kernel's: one compare-and-swap of the claim)
    fn clear_if(&self, hart: usize, tid: u64) -> bool {
        self.claim[hart]
            .compare_exchange(tid, 0, Ordering::AcqRel, Ordering::Relaxed)
            .is_ok()
    }
}

const T: u64 = 1;
const U: u64 = 2;
const ADDR_T: usize = 0x1000;
const ADDR_U: usize = 0x2000;

fn takeover_races_the_light_path() {
    let cells = Arc::new(Cells {
        claim: [AtomicU64::new(0), AtomicU64::new(0)],
        buf: [AtomicUsize::new(0), AtomicUsize::new(0)],
    });
    // U was last loaded on hart 0
    cells.set(0, U, ADDR_U);
    let c1 = cells.clone();
    let other = thread::spawn(move || {
        // hart 1 loads U (U's holder was hart 0): the old hart's claim goes, if it still names U
        // (the protocol's own `claim`, not a copy of it: it clears hart 0's claim only if it still names U, and sets hart 1's)
        let tokens = Tokens::new();
        let mut u = fresh();
        u.enable_spare(&tokens);
        let mut mine = FpHart::new();
        mine.return_to_user(&u, &mut Dummy);
        u.set_holder(Some(0));
        claim(&*c1, &mut u, &mine, U, 1);
    });
    // hart 0 is running T, whose state is not in the registers yet: the lock-free paths must say no
    assert_eq!(
        light_target(&*cells, 0, T),
        None,
        "U's buffer offered for T"
    );
    assert!(
        !quiet_return(&*cells, 0, T, Lazy::Clean),
        "a quiet return for a thread that holds no claim"
    );
    // the load of T (under T's own lock), then its claim
    cells.set(0, T, ADDR_T);
    other.join().unwrap();
    // whatever hart 1 did, T's claim stands and names T's own buffer
    assert_eq!(
        light_target(&*cells, 0, T),
        Some(ADDR_T),
        "T's claim was lost"
    );
    assert!(quiet_return(&*cells, 0, T, Lazy::Dirty));
    assert_eq!(cells.claim(1), U);
}

/// A register file that records the last load, for `claim_quiet`.
struct Loaded(u8);
impl StateUnit for Loaded {
    type Regs = u8;
    fn save(&mut self) -> u8 {
        self.0
    }
    fn load(&mut self, r: &u8) {
        self.0 = *r;
    }
}

fn quiet_claim_races_a_locked_takeover() {
    let cells = Arc::new(Cells {
        claim: [AtomicU64::new(0), AtomicU64::new(0)],
        buf: [AtomicUsize::new(0), AtomicUsize::new(0)],
    });
    // U ran last on hart 0, and is now runnable on hart 1
    cells.set(0, U, ADDR_U);
    let c1 = cells.clone();
    let other = thread::spawn(move || {
        let tokens = Tokens::new();
        let mut u = fresh();
        u.enable_spare(&tokens);
        let mut mine = FpHart::new();
        mine.return_to_user(&u, &mut Dummy);
        claim(&*c1, &mut u, &mine, U, 1);
    });
    // hart 0 returns T with no lock: its saved copy goes in, and hart 0 claims it
    let t_regs: u8 = 7;
    let mut unit = Loaded(0);
    claim_quiet(&*cells, &mut unit, &t_regs, T, 0);
    assert_eq!(unit.0, 7);
    other.join().unwrap();
    assert_eq!(cells.claim(0), T, "the takeover of U wiped T's quiet claim");
    assert_eq!(cells.claim(1), U);
}

/// A thread's record behind its own lock (the kernel's `THREAD`).
struct Record(Mutex<UnitThread<u8>>);

impl Held<u8> for Record {
    fn hold<X>(&self, f: impl FnOnce(&mut UnitThread<u8>) -> X) -> X {
        f(&mut self.0.lock().unwrap())
    }
}

fn a_save_into_a_claimed_buffer_races_the_thread_ending() {
    let cells = Arc::new(Cells {
        claim: [AtomicU64::new(0), AtomicU64::new(0)],
        buf: [AtomicUsize::new(0), AtomicUsize::new(0)],
    });
    let tokens = Tokens::new();
    let mut t = fresh();
    t.enable_spare(&tokens);
    // hart 0's unit holds T's state: its claim names T and T's box
    cells.set(0, T, t.regs_ptr().unwrap() as usize);
    let record = Arc::new(Record(Mutex::new(t)));
    let (c1, r1) = (cells.clone(), record.clone());
    let other = thread::spawn(move || {
        drop(retire(&*c1, &*r1, T));
    });
    record.hold(|t| {
        if let Some(buf) = light_target(&*cells, 0, T) {
            assert_eq!(
                t.regs_ptr().map(|p| p as usize),
                Some(buf),
                "a save into a box that is gone"
            );
        }
    });
    other.join().unwrap();
    assert_eq!(cells.claim(0), 0, "a claim outlived the state it names");
}

/// T388: a debugger's write (`write_regs`: in place, under the thread's own lock, after its claim is dropped) races hart 0's lock-free look at the claim
/// (`light_target`, read under the same lock). Asserted: a claim read under the lock names the box the state is in now (the write keeps the box), the written
/// state is the state afterwards, and no claim outlives the write.
fn a_debuggers_write_races_a_claimed_save() {
    let cells = Arc::new(Cells {
        claim: [AtomicU64::new(0), AtomicU64::new(0)],
        buf: [AtomicUsize::new(0), AtomicUsize::new(0)],
    });
    let tokens = Arc::new(Tokens::new());
    let mut t = fresh();
    assert!(t.enable_spare(&tokens));
    cells.set(0, T, t.regs_ptr().unwrap() as usize);
    let record = Arc::new(Record(Mutex::new(t)));
    let (c1, r1, k1) = (cells.clone(), record.clone(), tokens.clone());
    let other = thread::spawn(move || {
        r1.hold(|t| {
            kcore::fp::drop_claim(&*c1, T);
            assert!(t.write_regs(&k1, |r| *r = 9));
        });
    });
    record.hold(|t| {
        if let Some(buf) = light_target(&*cells, 0, T) {
            assert_eq!(
                t.regs_ptr().map(|p| p as usize),
                Some(buf),
                "a claim names a box the write left"
            );
        }
    });
    other.join().unwrap();
    record.hold(|t| assert_eq!(t.regs(), Some(&9)));
    assert_eq!(cells.claim(0), 0, "a claim outlived the write");
}

#[cfg(loom)]
#[test]
fn loom_a_debuggers_write_races_a_claimed_save() {
    loom::model(a_debuggers_write_races_a_claimed_save);
}

#[cfg(shuttle)]
#[test]
fn shuttle_a_debuggers_write_races_a_claimed_save() {
    shuttle::check_random(a_debuggers_write_races_a_claimed_save, 2000);
}

#[cfg(loom)]
#[test]
fn loom_a_save_into_a_claimed_buffer_races_the_thread_ending() {
    loom::model(a_save_into_a_claimed_buffer_races_the_thread_ending);
}

#[cfg(shuttle)]
#[test]
fn shuttle_a_save_into_a_claimed_buffer_races_the_thread_ending() {
    shuttle::check_random(a_save_into_a_claimed_buffer_races_the_thread_ending, 2000);
}

#[cfg(loom)]
#[test]
fn loom_quiet_claim_races_a_locked_takeover() {
    loom::model(quiet_claim_races_a_locked_takeover);
}

#[cfg(shuttle)]
#[test]
fn shuttle_quiet_claim_races_a_locked_takeover() {
    shuttle::check_random(quiet_claim_races_a_locked_takeover, 2000);
}

#[cfg(loom)]
#[test]
fn loom_takeover_races_the_light_path() {
    loom::model(takeover_races_the_light_path);
}

#[cfg(shuttle)]
#[test]
fn shuttle_takeover_races_the_light_path() {
    shuttle::check_random(takeover_races_the_light_path, 2000);
}
