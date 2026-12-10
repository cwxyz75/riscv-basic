//! The handle table's directory and its cell (OSP3, OD276, OD319): the layout of the directory, blocks that never move, the retire of blocks through the
//! kernel's epoch domain, and the cell's lock (instance order, `held_mut`). The races are `kcore/tests/hview_concurrency.rs`.
#![cfg(not(any(loom, shuttle)))]
use abi::rights::Rights;
use kcore::hview::{CellDir, Lookup};
use kcore::ipc::{event_create, KOwned};
use klock::htcell::HtCell;
use klock::htdir::Dir;
use std::sync::Once;

/// A registry over the kernel's kind of store of slots (OSP4), on the hook machine.
fn objs() -> KOwned {
    KOwned::with(kcore::object::Registry::with_cells(std::sync::Arc::new(
        klock::objcells::SpinCells::<kcore::ipc::KObj, klock::aslock::HookMachine>::new(),
    )))
}

/// The kernel's domain, installed once for this binary (one participant: the host's hart 0). Every test below runs on whichever thread, all of them as hart 0
/// of a one-thread-at-a-time host: the tests share the domain's bag, so they take the lock.
fn domain() -> std::sync::MutexGuard<'static, ()> {
    static ONCE: Once = Once::new();
    static LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
    ONCE.call_once(|| {
        klock::kdomain::install(Box::leak(Box::new(klock::epoch::Domain::new(
            1,
            klock::epoch::Config::KERNEL,
        ))));
    });
    LOCK.lock().unwrap_or_else(|e| e.into_inner())
}

#[test]
fn the_directory_covers_the_slots_it_was_extended_to_and_no_cell_moves() {
    let _g = domain();
    let d = Dir::new();
    assert!(d.cell(0).is_none(), "an empty directory has no cell");
    assert_eq!(d.bytes(), 0);
    d.extend(3).unwrap();
    let first = d.cell(2).unwrap() as *const _;
    assert!(d.cell(16).is_none(), "the first chunk holds 16 cells");
    // (extended in steps across every chunk, the small ones and the leaves)
    let mut at = Vec::new();
    for n in [17, 40, 100, 300, 600, 1200, 2048, 2049, 3500, 9000] {
        d.extend(n).unwrap();
        for s in [0usize, 2, 15, 16, 31, 32, 63, 64, n - 1]
            .into_iter()
            .filter(|&s| s < n)
        {
            assert!(d.cell(s).is_some(), "slot {s} of {n}");
        }
        assert_eq!(d.cell(2).unwrap() as *const _, first, "a cell moved at {n}");
        at.push((n, d.cell(n - 1).unwrap() as *const _));
    }
    for (n, p) in at {
        assert_eq!(
            d.cell(n - 1).unwrap() as *const _,
            p,
            "the cell of slot {} moved",
            n - 1
        );
    }
    assert!(d.bytes() > 9000 * 24, "the cells are counted");
    // every slot's cell is its own
    let mut ptrs: Vec<usize> = (0..9000)
        .map(|s| d.cell(s).unwrap() as *const _ as usize)
        .collect();
    ptrs.sort_unstable();
    ptrs.dedup();
    assert_eq!(ptrs.len(), 9000);
    // SAFETY: the test's own directory: no table writes it, no reader holds a cell.
    unsafe { d.reset() };
}

#[test]
fn a_reset_retires_its_blocks_through_the_epoch_and_empties_the_directory() {
    let _g = domain();
    let d = Dir::new();
    d.extend(5000).unwrap();
    let kept = d.cell(10).unwrap();
    kept.set(0, entry());
    assert!(kept.read(0).is_ok());
    // (a reader inside a section when the blocks are taken out keeps its cell: they are freed only two epochs after the removal)
    let section = klock::kdomain::pin();
    // SAFETY: the test's own directory: no table writes it, no reader holds a cell.
    unsafe { d.reset() };
    assert!(d.cell(10).is_none(), "the directory is empty again");
    assert_eq!(d.bytes(), 0);
    assert!(klock::kdomain::pending(), "the blocks wait for the epoch");
    assert!(
        kept.read(0).is_ok(),
        "the pinned reader's cell is still there"
    );
    assert_eq!(
        klock::kdomain::reclaim(|_| {}),
        0,
        "nothing is due while a section from before is open"
    );
    drop(section);
    let mut freed = 0;
    for _ in 0..4 {
        freed += klock::kdomain::reclaim(|_| {});
    }
    assert!(
        freed > 0 && !klock::kdomain::pending(),
        "the blocks go when no section is left"
    );
    // (made again, as new)
    d.extend(5).unwrap();
    assert!(d.cell(4).unwrap().read(0).is_err());
}

fn entry() -> kcore::handle::Entry {
    kcore::handle::Entry {
        obj: kcore::object::ObjId::from_words([3, 0]).unwrap(),
        rights: Rights(7),
    }
}

/// What the slot sink of this binary was given (OSP5).
static SUNK: std::sync::Mutex<Vec<u32>> = std::sync::Mutex::new(Vec::new());

fn sink(i: u32) {
    SUNK.lock().unwrap_or_else(|e| e.into_inner()).push(i);
}

#[test]
fn a_retired_slot_comes_back_through_the_sink_after_the_epoch() {
    let _g = domain();
    // (OSP5: with no sink installed a slot is not retired, so it cannot be reclaimed into nowhere: the store gives it back at once)
    assert!(!klock::kdomain::retire_slot(40_000), "no sink yet");
    klock::kdomain::set_slot_sink(sink);
    assert!(klock::kdomain::retire_slot(41_000));
    assert!(klock::kdomain::retire_slot(42_000));
    for _ in 0..4 {
        klock::kdomain::reclaim_slots();
    }
    let mut back: Vec<u32> = SUNK
        .lock()
        .unwrap()
        .iter()
        .copied()
        .filter(|&i| i >= 41_000)
        .collect();
    back.sort_unstable();
    assert_eq!(back, [41_000, 42_000]);
}

#[test]
fn a_cell_looks_up_with_no_lock_and_a_change_goes_through_the_lock() {
    let _g = domain();
    let mut reg = objs();
    let cell = HtCell::standalone(7, 16);
    assert_eq!(cell.pid(), 7);
    let h = {
        let mut t = cell.lock();
        event_create(&mut reg.cx(), &mut t).unwrap()
    };
    // (no lock held here: a lookup is a read of the published cell)
    let e = Lookup::get(&cell, h).unwrap();
    assert_eq!(e.rights, Rights::EVENT);
    {
        let mut t = cell.lock();
        t.close(&mut reg.cx(), h).unwrap();
    }
    assert_eq!(Lookup::get(&cell, h), Err(abi::status::Status::BadHandle));
    assert_eq!(Lookup::id(&cell), {
        let t = cell.lock();
        t.id()
    });
}

#[test]
fn two_tables_lock_the_lower_process_first_whatever_the_argument_order() {
    let _g = domain();
    let (a, b) = (HtCell::standalone(9, 4), HtCell::standalone(4, 4));
    let (ga, gb) = HtCell::lock_two(&a, &b);
    drop((ga, gb));
    let (gb, ga) = HtCell::lock_two(&b, &a);
    drop((gb, ga));
}

#[test]
#[should_panic(expected = "without its HT lock")]
fn held_mut_without_the_lock_panics_once_the_machine_has_hooks() {
    let _g = domain();
    install_hooks();
    let c = HtCell::standalone(1, 4);
    let _ = c.held_mut();
}

/// The host tests run no machine: `held` and `locked_here` ask the lock only when hooks are installed, so this installs hooks of one hart that do nothing
/// (for the rest of the binary's life: the tests that need none take the lock anyway).
fn install_hooks() {
    static HOOKS: klock::aslock::Hooks = klock::aslock::Hooks {
        irq_save: || false,
        irq_restore: |_| {},
        hart: || 0,
        relax: || {},
        acquired: |_, _| {},
        released: |_, _| {},
        cycles: || 0,
        counted: |_, _, _| {},
        preemption_disabled: || true,
        preemption_disabled_masks_irqs: false,
        pinned: || {},
        unpinned: || {},
    };
    klock::aslock::install(&HOOKS);
}

#[test]
fn a_lookup_under_the_held_lock_answers_as_the_cells_do() {
    // (OD320: `get_locked`, the path of a call that holds its table, reads the table itself; the answer must be the cells' for a live, a closed and a
    // stale handle, with the lock held and without it)
    let _g = domain();
    install_hooks();
    let mut reg = objs();
    let cell = HtCell::standalone(5, 16);
    let (live, closed, stale) = {
        let mut t = cell.lock();
        let live = event_create(&mut reg.cx(), &mut t).unwrap();
        let closed = event_create(&mut reg.cx(), &mut t).unwrap();
        t.close(&mut reg.cx(), closed).unwrap();
        let stale = event_create(&mut reg.cx(), &mut t).unwrap();
        t.close(&mut reg.cx(), stale).unwrap();
        // (the slot of the stale handle is used again: its generation moved on)
        let _again = event_create(&mut reg.cx(), &mut t).unwrap();
        (live, closed, stale)
    };
    let cases = [
        live,
        closed,
        stale,
        abi::Handle(0),
        abi::Handle(u32::MAX as u64),
    ];
    let unlocked: Vec<_> = cases.iter().map(|&h| Lookup::get(&cell, h)).collect();
    assert!(!cell.locked_here());
    assert_eq!(
        cases
            .iter()
            .map(|&h| cell.get_locked(h))
            .collect::<Vec<_>>(),
        unlocked,
        "without the lock: the cells' read"
    );
    let held = cell.lock();
    assert!(cell.locked_here());
    let locked: Vec<_> = cases.iter().map(|&h| cell.get_locked(h)).collect();
    drop(held);
    assert_eq!(locked, unlocked, "with the lock: the table's read");
    assert!(locked[0].is_ok());
    assert!(locked[1..]
        .iter()
        .all(|r| *r == Err(abi::status::Status::BadHandle)));
}
