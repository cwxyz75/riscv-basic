//! T317 (PG1, PG2, TLB2): a store racing a pager's writeback begin is never lost. A hart stores through a writable translation it has cached, with
//! nothing told to the kernel; the pager's begin puts the dirty page in transit, takes the write permission off the page table, **and shoots the
//! hart's cached translation down before the call returns**; the pager then reads the page, and ends the writeback. A store the pager's read did
//! not see must then have faulted (and made the page dirty again): at the end the page is clean only if the disk has every store. Run with
//!   RUSTFLAGS="--cfg shuttle" cargo test -p kcore --release --test pager_writeback_concurrency
//! (`make os-models` does). Without the cfg this file is empty. The negative control leaves out the shootdown: the same body must then fail (a store
//! through a stale translation, after the pager read, and the page clean).
#![cfg(shuttle)]

use kcore::pagemap::{PageMap, PageState};
use shuttle::{
    sync::{
        atomic::{AtomicBool, AtomicU64, Ordering},
        Arc, Mutex,
    },
    thread,
};

/// What the locks protect: the page's state, and the page table's write bit for it.
struct Kernel {
    map: PageMap,
    pte_write: bool,
}

struct World {
    k: Mutex<Kernel>,
    /// The hart's cached translation of the page, writable (a TLB entry: the hart's own, and what a shootdown clears).
    tlb_write: AtomicBool,
    /// The page's contents: how many stores have reached it.
    data: AtomicU64,
    /// An instruction in flight: an interrupt (the shootdown's) is taken between instructions, never inside the store.
    insn: Mutex<()>,
}

const STORES: u64 = 3;

/// One store, as the hardware does it: through a cached writable translation with nothing told, or through the page table (a fault when it
/// lacks write: the kernel marks the page dirty and makes the translation writable).
fn store(w: &World) {
    {
        let _i = w.insn.lock().unwrap();
        if w.tlb_write.load(Ordering::SeqCst) {
            w.data.fetch_add(1, Ordering::SeqCst);
            return;
        }
    }
    let mut k = w.k.lock().unwrap();
    if !k.pte_write {
        // the fault: the page is dirty, and writable (the table, then the cache)
        k.map.mark_dirty(0);
        k.pte_write = true;
    }
    w.tlb_write.store(true, Ordering::SeqCst);
    w.data.fetch_add(1, Ordering::SeqCst);
}

fn store_is_never_lost(buggy: bool) {
    let mut map = PageMap::from_run(1, 100);
    // the page was stored to before: dirty, with a writable translation cached
    map.mark_dirty(0);
    let w = Arc::new(World {
        k: Mutex::new(Kernel {
            map,
            pte_write: true,
        }),
        tlb_write: AtomicBool::new(true),
        data: AtomicU64::new(1),
        insn: Mutex::new(()),
    });
    let w2 = w.clone();
    let storer = thread::spawn(move || {
        for _ in 0..STORES {
            store(&w2);
        }
    });
    // the pager: begin (state, then the table), the shootdown, the read, the end
    {
        let mut k = w.k.lock().unwrap();
        assert_eq!(k.map.begin_writeback(0, 1), 1);
        k.pte_write = false;
    }
    if !buggy {
        // (the call does not return until every hart that ran the space has dropped its translation)
        let _i = w.insn.lock().unwrap();
        w.tlb_write.store(false, Ordering::SeqCst);
    }
    let on_disk = w.data.load(Ordering::SeqCst);
    w.k.lock().unwrap().map.end_writeback(0, 1);
    storer.join().unwrap();
    let k = w.k.lock().unwrap();
    if k.map.state(0) == Some(PageState::Clean) {
        assert_eq!(
            w.data.load(Ordering::SeqCst),
            on_disk,
            "a lost store: the page is clean and the disk lacks a store the pager's read did not see"
        );
    }
}

#[test]
fn shuttle_a_store_racing_a_writeback_begin_is_never_lost() {
    shuttle::check_random(|| store_is_never_lost(false), 3000);
}

#[test]
#[should_panic(expected = "a lost store")]
fn shuttle_without_the_shootdown_a_store_is_lost() {
    shuttle::check_random(|| store_is_never_lost(true), 3000);
}
