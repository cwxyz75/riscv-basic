//! ODV3: a wired source's creators and the burial of its older, dead owner, with no `OBJ0` between them (`interrupt_create` is a call with no global lock
//! now). The source's word (`kcore::irqown`) is the whole of their agreement: a creator **claims** it with one compare-and-swap before it takes the source's
//! route and makes its object, names its object in it after (`set`), and the burial of a dead owner takes the word for itself (`BURY`) until its end of the
//! route is made.
//!
//! The model: source 1's word names slot 0, an object that is dead (its slot holds nothing), and the route is held (by that old object). Two creators (slots 1
//! and 2) and the old owner's burial run at once. A creator's steps are those of `interrupt_create`: the claim, the route taken (a store: `aia::take`
//! installs), the object made (its slot published) and `set`; a burial's: `release_unless_owned`, the route ended, `buried`.
//!
//! Properties, at the end:
//!   (1) at most one creator wins (the other is refused with BAD_STATE), and one that does not win found a burial at the word and waits for it (the model
//!       cannot spin: it gives up there);
//!   (2) the winner's route is live: the route word still names it, so the older burial did not end it after the claim;
//!   (3) the source's word names the winner.
//!
//! Run with
//!   RUSTFLAGS="--cfg loom" cargo test -p kcore --release --test irqown_claim --target-dir target/loom
//! Negative control (must FAIL): `--features fault-irqown-no-claim` (no claim, and a burial that clears the word before it ends the route: today's order, which
//! `OBJ0` made safe).
#![cfg(loom)]
use kcore::irqown::{Claim, IrqOwners};
use kcore::object::ObjId;
use kcore::sync::{AtomicU32, AtomicU64, Ordering};
use loom::sync::Arc;
use loom::thread;

const IRQ: u32 = 1;

struct World {
    owners: IrqOwners,
    /// The generation each slot's object has, 0: none.
    gens: [AtomicU64; 3],
    /// The route of the source: 0 ended, else the slot index plus one of the object it was taken for.
    route: AtomicU32,
    wins: AtomicU32,
    /// Creators that found a burial at the word and gave up (the real one waits).
    burying: AtomicU32,
}

impl World {
    fn published(&self, i: u32) -> Option<u64> {
        let g = self.gens.get(i as usize)?.load(Ordering::Acquire);
        (g != 0).then_some(g)
    }
}

fn creator(w: &World, slot: u32) {
    let published = |i| w.published(i);
    match w.owners.try_claim_with(&published, IRQ, |_live| true) {
        Claim::Won => {}
        Claim::Refused => return,
        Claim::Burying => {
            // (the real creator looks again; the model, which cannot spin, ends here: no route was taken)
            w.burying.fetch_add(1, Ordering::SeqCst);
            return;
        }
    }
    w.route.store(slot + 1, Ordering::SeqCst); // (`aia::take`)
    w.gens[slot as usize].store(1, Ordering::Release); // (the object is made)
    w.owners
        .set(IRQ, ObjId::from_words([u64::from(slot), 1]).unwrap());
    w.wins.fetch_add(1, Ordering::SeqCst);
}

fn burial(w: &World) {
    let published = |i| w.published(i);
    if w.owners
        .release_unless_owned_with(&published, IRQ, |_live| true)
    {
        w.route.store(0, Ordering::SeqCst); // (`aia::release`)
        w.owners.buried(IRQ);
    }
}

#[test]
fn two_creators_and_an_older_burial_leave_one_live_route() {
    run(true);
}

/// The late burial finds the word already 0 (an earlier create over the dead owner failed and cleared it): it must still not end a new owner's route.
#[test]
fn a_burial_that_finds_the_word_clear_does_not_end_a_new_route() {
    run(false);
}

fn run(old_named: bool) {
    let mut b = loom::model::Builder::new();
    b.preemption_bound = Some(3);
    b.check(move || {
        let w = Arc::new(World {
            owners: IrqOwners::new(4),
            gens: [AtomicU64::new(0), AtomicU64::new(0), AtomicU64::new(0)],
            route: AtomicU32::new(1),
            wins: AtomicU32::new(0),
            burying: AtomicU32::new(0),
        });
        // (the source's old, dead owner: slot 0)
        w.owners.claim_with(&|_| None, IRQ, |_| false).unwrap();
        if old_named {
            w.owners.set(IRQ, ObjId::from_words([0, 1]).unwrap());
        } else {
            // (the create over the dead owner failed: its claim is given up and the word is 0)
            w.owners.unclaim(IRQ);
        }
        let ts: Vec<_> = [1u32, 2]
            .into_iter()
            .map(|slot| {
                let w = Arc::clone(&w);
                thread::spawn(move || creator(&w, slot))
            })
            .collect();
        {
            let w = Arc::clone(&w);
            thread::spawn(move || burial(&w)).join().unwrap();
        }
        for t in ts {
            t.join().unwrap();
        }
        let (wins, burying) = (
            w.wins.load(Ordering::SeqCst),
            w.burying.load(Ordering::SeqCst),
        );
        assert!(wins <= 1, "two creators won the same source");
        if wins == 0 {
            assert!(burying > 0, "no creator won and none waited for a burial");
            return;
        }
        let owner = w
            .owners
            .owner_with(&|i| w.published(i), IRQ)
            .expect("the source has an owner");
        assert!(owner.to_words()[0] == 1 || owner.to_words()[0] == 2);
        assert_eq!(
            w.route.load(Ordering::SeqCst),
            u32::try_from(owner.to_words()[0]).unwrap() + 1,
            "the winner's route is live: the older burial did not end it"
        );
    });
}
