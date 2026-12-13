//! The address-space lock's holder (L17): the lifetime transmute in `hold`, the drop order, and `take` against a live holder.
use kcore::aspace::AddressSpace;
use kcore::pagetable::PageTable;
use kcore::Mm;
use klock::aslock::AsCell;
use std::sync::Arc;

mod mem {
    use kcore::pagetable::PhysMem;
    use std::collections::HashMap;
    #[derive(Default)]
    pub struct Mem(HashMap<u64, u64>);
    impl PhysMem for Mem {
        fn read_u64(&self, pa: u64) -> u64 {
            *self.0.get(&pa).unwrap_or(&0)
        }
        fn write_u64(&mut self, pa: u64, v: u64) {
            self.0.insert(pa, v);
        }
    }
}

fn cell(pid: u64) -> Arc<AsCell> {
    let mut mm = Mm {
        db: kcore::frame::FrameDb::new(64, 8),
        mem: mem::Mem::default(),
    };
    let table = PageTable::new(&mut mm).unwrap();
    Arc::new(AsCell::new(pid, AddressSpace::new(table)))
}

#[test]
fn a_holder_gives_access_and_lets_go_in_order() {
    let c = cell(3);
    let root = c.root();
    {
        let _h = AsCell::hold(&c);
        assert!(c.held());
        assert_eq!(c.held_ref().table().root(), root);
        assert_eq!(c.held_mut().region_count(), 0);
        assert_eq!(Arc::strong_count(&c), 2, "the holder keeps the cell alive");
    }
    assert_eq!(Arc::strong_count(&c), 1, "and lets it go");
    // the lock is free again: a second hold works
    let _again = AsCell::hold(&c);
}

#[test]
fn a_cell_nobody_holds_can_be_taken() {
    let c = cell(4);
    let space = AsCell::take(c);
    drop(space);
}

#[test]
#[should_panic(expected = "another holder")]
fn a_cell_with_a_live_holder_cannot_be_taken() {
    let c = cell(5);
    let h = AsCell::hold(&c);
    let _ = AsCell::take(c); // the holder still has a clone
    drop(h);
}

/// T297 round 3: the count of table frames the frame audit reads is the cell's own, shared with the space and agreeing with it, and a pooled cell keeps it
/// through arm and vacate without allocating a new one.
#[test]
fn the_tables_counter_is_the_cells_and_survives_arm_and_vacate() {
    let mut mm = Mm {
        db: kcore::frame::FrameDb::new(64, 40),
        mem: mem::Mem::default(),
    };
    let mut jobs = kcore::job::Jobs::new();
    let mut pooled = Arc::new(AsCell::vacant());
    let id = pooled.counter().addr();
    assert_eq!(pooled.published_tables(), 0);
    let mut first: Option<u64> = None;
    for pid in [7u64, 8] {
        let table = PageTable::new(&mut mm).unwrap();
        let space = AddressSpace::new_owned_in(table, pid, pooled.counter());
        AsCell::arm(&mut pooled, pid, space).ok().unwrap();
        assert!(
            pooled.counter().addr() == id,
            "one counter for the cell's life"
        );
        // (a space made in a pooled cell starts its count again: what the last space held is not this one's)
        assert_eq!(pooled.published_tables(), 0, "a new space has no tables");
        {
            let _h = AsCell::hold(&pooled);
            pooled
                .held_mut()
                .reserve_tables(&mut mm, &mut jobs, kcore::job::JobId::ROOT, 0x40_0000, 1)
                .unwrap();
            assert_eq!(pooled.published_tables(), pooled.held_ref().table_pages());
            assert!(pooled.published_tables() >= 1);
            // (the same mapping builds the same tables in the second space as in the first: the count did not carry over)
            let n = *first.get_or_insert(pooled.published_tables());
            assert_eq!(
                pooled.published_tables(),
                n,
                "the count is this space's own"
            );
        }
        let space = AsCell::vacate(&mut pooled);
        assert!(pooled.counter().addr() == id);
        assert!(
            space.table_pages() >= 1,
            "the space taken out still reads its count"
        );
        space.finish_destroy_user(&mut mm);
    }
}

/// KSC4: a pooled cell keeps the growth record its process's handle table shares through `arm` and `vacate`.
#[test]
fn a_cell_keeps_its_growth_record_through_arm_and_vacate() {
    use klock::aslock::AsCell;
    let mut cell = std::sync::Arc::new(AsCell::vacant());
    let g = cell.handle_growth().clone();
    let space = AsCell::vacate(&mut cell);
    assert!(std::sync::Arc::ptr_eq(&g, cell.handle_growth()), "vacate");
    AsCell::arm(&mut cell, 7, space).ok().unwrap();
    assert!(std::sync::Arc::ptr_eq(&g, cell.handle_growth()), "arm");
}

/// ORG4: a process's end is two words of its cell, readable with no lock: the first code wins, each starts at none, and a pooled cell starts its next process
/// with both empty (`arm` and `vacate` make the cell new).
#[test]
fn the_end_words_keep_the_first_code_and_are_reset_by_arm() {
    let mut cell = Arc::new(AsCell::vacant());
    assert_eq!(
        (cell.killed(), cell.exit_code(), cell.ending()),
        (None, None, 0)
    );
    assert!(cell.set_killed(-9), "the first code is taken");
    assert!(!cell.set_killed(3), "the second is not");
    assert_eq!(cell.killed(), Some(-9));
    assert_eq!(cell.ending(), 1);
    assert!(cell.set_exit_code(0), "a code of 0 is a code");
    assert!(!cell.set_exit_code(5));
    assert_eq!(cell.exit_code(), Some(0));
    assert_eq!(cell.ending(), 3);
    let space = AsCell::vacate(&mut cell);
    assert_eq!(
        (cell.killed(), cell.exit_code()),
        (None, None),
        "a vacated cell is new"
    );
    cell.set_killed(i32::MIN);
    assert_eq!(cell.killed(), Some(i32::MIN), "every code round-trips");
    AsCell::arm(&mut cell, 7, space).ok().unwrap();
    assert_eq!(
        (cell.killed(), cell.exit_code(), cell.ending()),
        (None, None, 0),
        "arm resets both words"
    );
}

/// ORG4, the set-then-bump order: the code is stored by the `mark` of `kcore::attention::raise`, which runs before the word is bumped, so a reader that sees the
/// new attention value sees the word. Checked on the real `raise`, deterministically: inside `mark` the word has not moved, after it has and the code is there.
/// The negative control (`fault-attention-bump-first`, which bumps first) fails the first assertion.
#[test]
fn the_end_word_is_stored_before_the_attention_bump() {
    let cell = Arc::new(AsCell::vacant());
    let before = cell.attention().load();
    let mut marked = false;
    kcore::attention::raise(
        cell.attention(),
        7,
        0,
        || {
            assert_eq!(
                cell.attention().load(),
                before,
                "the word was bumped before the mark was stored"
            );
            cell.set_killed(-3);
            marked = true;
        },
        |_| 0,
        |_| {},
    );
    assert!(marked);
    assert_ne!(cell.attention().load(), before, "the word moved");
    assert_eq!(cell.killed(), Some(-3), "and the code was there");
}

/// A cell that is not the pool's (the boot loader's, made by `AsCell::new`) is dropped by `give`, whatever slot is out: stored there, two live cells would
/// share a slot and the stack of free slots would be corrupted (OLF1 review).
#[test]
fn a_pool_drops_a_cell_that_is_not_its_own() {
    let pool = klock::aspool::AsPool::try_new(1).expect("memory for the pool");
    let mine = pool.take().expect("the one cell");
    pool.give(cell(7));
    assert!(pool.take().is_none(), "the foreign cell went into the pool");
    pool.give(mine);
    assert_eq!(pool.take().expect("the pool's cell is back").pool_slot(), 0);
}
