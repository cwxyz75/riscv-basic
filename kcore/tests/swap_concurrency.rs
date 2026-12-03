//! T324 (PG1, TLB2, COW1): a swap write-out racing a store and a SNAPSHOT never loses a store and never frees a frame that is no longer the page's. A hart
//! stores through a writable translation it has cached, with nothing told to the kernel; a snapshot takes the page's frame into a hidden node; the sweep
//! puts the clean page in transit, takes the write permission off the page table **and shoots the hart's cached translation down**, stages the page (the
//! copy the device is given), and frees the frame **only when the write is acknowledged and the page is still in transit**: a store (its fault ends the
//! transit) or a snapshot (which ends it too) in between keeps the frame. A store after the page is on swap faults, reads the page back from the copy and
//! stores into it. At the end every store is in the page (or in its copy on swap), and no frame was freed after a snapshot took it. Run with
//!   RUSTFLAGS="--cfg shuttle" cargo test -p kcore --release --test swap_concurrency
//! (`make os-models` does). Without the cfg this file is empty. Negative controls: leaving out the shootdown loses a store; leaving out the snapshot's end of
//! the transit frees a frame the hidden node owns.
#![cfg(shuttle)]

use kcore::pagemap::{PageMap, PageState};
use shuttle::{
    sync::{
        atomic::{AtomicBool, AtomicU64, Ordering},
        Arc, Mutex,
    },
    thread,
};

struct Kernel {
    map: PageMap,
    pte_write: bool,
    /// The snapshot took the frame into a hidden node.
    snapshot_took: bool,
    /// The content the swap device holds (the staged copy).
    swap_copy: u64,
    /// A frame was freed for the swap after a snapshot took it.
    freed_after_snapshot: bool,
}

struct World {
    k: Mutex<Kernel>,
    /// The hart's cached translation of the page, writable (a TLB entry: the hart's own, and what a shootdown clears).
    tlb_write: AtomicBool,
    /// The page's contents (while it has a frame): how many stores have reached it.
    data: AtomicU64,
    /// An instruction in flight: an interrupt (the shootdown's) is taken between instructions, never inside the store.
    insn: Mutex<()>,
}

const STORES: u64 = 3;
const FRAME: u64 = 100;

/// One store: through the cached translation with nothing told, or through the page table (a fault: a page on swap is read back first; the page's transit is
/// over, and the translation is writable).
fn store(w: &World) {
    {
        let _i = w.insn.lock().unwrap();
        if w.tlb_write.load(Ordering::SeqCst) {
            w.data.fetch_add(1, Ordering::SeqCst);
            return;
        }
    }
    let mut k = w.k.lock().unwrap();
    if k.map.swap_slot(0).is_some() {
        // the read-back: a new frame holds what the device has
        assert!(k.map.swap_in(0, FRAME + 1).is_some());
        w.data.store(k.swap_copy, Ordering::SeqCst);
    }
    if !k.pte_write {
        k.map.cancel_transit(0);
        k.map.mark_dirty(0);
        k.pte_write = true;
    }
    w.tlb_write.store(true, Ordering::SeqCst);
    w.data.fetch_add(1, Ordering::SeqCst);
}

fn swap_out_is_never_wrong(no_shootdown: bool, snapshot_keeps_transit: bool) {
    let mut map = PageMap::from_run(1, FRAME);
    // the page was used, not stored to since it was last written out or read in: clean, with a writable translation cached
    map.touch(0);
    let w = Arc::new(World {
        k: Mutex::new(Kernel {
            map,
            pte_write: true,
            snapshot_took: false,
            swap_copy: 0,
            freed_after_snapshot: false,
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
    let w3 = w.clone();
    let snapshotter = thread::spawn(move || {
        // (a SNAPSHOT: the page's frame goes to the hidden node with the whole index, and the transit is over: `Vmos::place_hidden` calls
        // `PageMap::cancel_all_transit`, the function used here)
        let mut k = w3.k.lock().unwrap();
        if !snapshot_keeps_transit {
            k.map.cancel_all_transit();
        }
        k.snapshot_took = true;
    });
    // the sweep: begin (the page in transit, the table's write bit off)
    let began = {
        let mut k = w.k.lock().unwrap();
        let took = !k.snapshot_took && k.map.set_transit(0);
        if took {
            k.pte_write = false;
        }
        took
    };
    if began {
        if !no_shootdown {
            let _i = w.insn.lock().unwrap();
            w.tlb_write.store(false, Ordering::SeqCst);
        }
        // stage: the recheck, then the copy
        let staged = {
            let k = w.k.lock().unwrap();
            (k.map.state(0) == Some(PageState::Transit)).then(|| w.data.load(Ordering::SeqCst))
        };
        // the write is acknowledged: the frame goes only if the page is still in transit
        if let Some(copy) = staged {
            let mut k = w.k.lock().unwrap();
            if k.map.state(0) == Some(PageState::Transit) {
                assert!(k.map.swap_out(0, 7).is_some());
                k.swap_copy = copy;
                if k.snapshot_took {
                    k.freed_after_snapshot = true;
                }
            }
        }
    }
    storer.join().unwrap();
    snapshotter.join().unwrap();
    let k = w.k.lock().unwrap();
    // every store is somewhere: in the page, or, if the page is still out on swap, in its copy
    let total = 1 + STORES;
    let have = if k.map.swap_slot(0).is_some() {
        k.swap_copy
    } else {
        w.data.load(Ordering::SeqCst)
    };
    assert_eq!(have, total, "a lost store: the page lacks a store");
    assert!(
        !k.freed_after_snapshot,
        "a freed frame the hidden node owns: the snapshot took the page while it was written out"
    );
}

#[test]
fn shuttle_a_swap_out_racing_a_store_and_a_snapshot_is_never_wrong() {
    shuttle::check_random(|| swap_out_is_never_wrong(false, false), 3000);
}

#[test]
#[should_panic(expected = "a lost store")]
fn shuttle_without_the_shootdown_a_store_is_lost() {
    shuttle::check_random(|| swap_out_is_never_wrong(true, false), 3000);
}

#[test]
#[should_panic(expected = "a freed frame the hidden node owns")]
fn shuttle_a_snapshot_that_leaves_the_transit_alone_loses_the_frame() {
    shuttle::check_random(|| swap_out_is_never_wrong(false, true), 3000);
}
