//! STR2: a stream write that waits for a grant (`kernel/src/user/pagers.rs::pager_wait_grant`, over `ksys::pager::grant_wait_begin`) and the events that end the wait, under loom and
//! shuttle. A wait for a grant has **no deadline**: a lost wake is a writer asleep for ever, holding the file's append hold.
//!
//! * **The waiter** takes the pager's `OBJ` (a mutex here), looks at the pager's life and at the file's limit (the family's `VMO` lock, taken **under** the pager's, as in the kernel's order),
//!   and links its node under the key `GRANT_KEY + page` **in the same hold**. A limit that already covers the page is "look again", not a wait.
//! * **The grant** (`pager_grant`) raises the limit in a section of the family, lets it go, and **then** takes the pager's `OBJ` and ends the waits of the keys the new limit covers.
//! * **The death** of the pager clears `alive`, then ends every wait.
//!
//! Whatever the interleaving of two writers, one grant and a death: every writer that linked is ended (a grant, or `PEER_CLOSED`), every writer that did not link either saw the
//! limit already raised or found the pager dead, and none is left linked.
//!
//! Negative control (must FAIL): `--features fault-grant-link-after-check`, the waiter looks at the limit in one hold of the pager's lock and links in another (a grant that raised the
//! limit and ended the waits between the two leaves the waiter linked for ever).
//!
//!   RUSTFLAGS="--cfg loom"    cargo test -p kcore --release --test grant_loom --target-dir target/loom
//!   RUSTFLAGS="--cfg shuttle" cargo test -p kcore --release --test grant_loom --target-dir target/shuttle
#![cfg(any(loom, shuttle))]

use kcore::aspace::VmoRef;
use kcore::pager::{self, ArenaWaiters, GRANT_KEY};
use std::sync::Arc;

#[cfg(loom)]
use loom::{sync::Mutex, thread};
#[cfg(shuttle)]
use shuttle::{sync::Mutex, thread};

const LINK_AFTER_CHECK: bool = cfg!(feature = "fault-grant-link-after-check");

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
        shuttle::check_random(move || f(), 3000);
        shuttle::check_pct(move || g(), 3000, 3);
    }
}

fn vmo() -> VmoRef {
    VmoRef { id: 7, uid: 7 }
}

/// The pager's state under its `OBJ`.
struct Pager {
    alive: bool,
    w: ArenaWaiters,
}

/// What a waiter's begin did.
#[derive(Debug, PartialEq, Eq, Clone, Copy)]
enum Begin {
    Linked,
    /// The limit already covers the page.
    Present,
    /// The pager is dead.
    Refused,
}

/// `grant_wait_begin`: pager lock, then the family's (the file's limit), then the link.
fn begin(pager: &Mutex<Pager>, fam: &Mutex<u64>, id: usize, page: u64) -> Begin {
    if LINK_AFTER_CHECK {
        {
            let g = pager.lock().unwrap();
            if !g.alive {
                return Begin::Refused;
            }
            if *fam.lock().unwrap() > page * 4096 {
                return Begin::Present;
            }
        }
        // (the lock was let go: a grant and its end may come here)
        let mut g = pager.lock().unwrap();
        if !g.alive {
            return Begin::Refused;
        }
        pager::link(&mut g.w, id);
        return Begin::Linked;
    }
    let mut g = pager.lock().unwrap();
    if !g.alive {
        return Begin::Refused;
    }
    if *fam.lock().unwrap() > page * 4096 {
        return Begin::Present;
    }
    pager::link(&mut g.w, id);
    Begin::Linked
}

/// `pager_grant`: the limit raised to `limit` in a section of the family, which ends; then the pager's lock, and the waits of the keys the limit covers end.
fn grant(pager: &Mutex<Pager>, fam: &Mutex<u64>, limit: u64) {
    {
        let mut f = fam.lock().unwrap();
        *f = (*f).max(limit);
    }
    loop {
        let mut out = [pager::Woken::default(); pager::BATCH];
        let n = pager::end_pages(
            &mut pager.lock().unwrap().w,
            (vmo().uid, GRANT_KEY, GRANT_KEY + limit / 4096),
            pager::encode(Ok(())),
            &mut out,
        );
        if n < pager::BATCH {
            return;
        }
    }
}

/// The death: `alive` cleared in one hold, then every wait ended.
fn death(pager: &Mutex<Pager>) {
    pager.lock().unwrap().alive = false;
    loop {
        let mut out = [pager::Woken::default(); pager::BATCH];
        let n = pager::end_all(
            &mut pager.lock().unwrap().w,
            pager::encode(Err(abi::status::Status::PeerClosed)),
            &mut out,
        );
        if n < pager::BATCH {
            return;
        }
    }
}

fn model(with_death: bool) {
    let mut w = ArenaWaiters::default();
    // (two writers wanting page 0 of the file: the second joins the first's ring)
    for t in 1..=2 {
        w.make(t, vmo(), GRANT_KEY);
    }
    let pager = Arc::new(Mutex::new(Pager { alive: true, w }));
    let fam = Arc::new(Mutex::new(0u64));
    let writers: Vec<_> = (0..2)
        .map(|i| {
            let (p, f) = (pager.clone(), fam.clone());
            thread::spawn(move || begin(&p, &f, i + 1, 0))
        })
        .collect();
    let granter = {
        let (p, f) = (pager.clone(), fam.clone());
        thread::spawn(move || grant(&p, &f, 4096))
    };
    let dier = with_death.then(|| {
        let p = pager.clone();
        thread::spawn(move || death(&p))
    });
    let begun: Vec<Begin> = writers.into_iter().map(|h| h.join().unwrap()).collect();
    granter.join().unwrap();
    if let Some(d) = dier {
        d.join().unwrap();
    }
    let g = pager.lock().unwrap();
    for (i, b) in begun.iter().enumerate() {
        if *b == Begin::Linked {
            assert_ne!(
                g.w.result(i + 1),
                0,
                "writer {i} linked and was never ended: it would sleep for ever"
            );
        }
        assert!(!g.w.linked(i + 1), "writer {i} is left linked");
    }
}

#[test]
fn a_grant_racing_a_writers_link_loses_no_wake() {
    explore(|| model(false));
}

#[test]
fn a_death_racing_a_grant_and_the_writers_ends_every_wait() {
    explore(|| model(true));
}
