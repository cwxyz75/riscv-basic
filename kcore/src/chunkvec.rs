//! The kernel's policy over `falloc`'s [`ChunkVec`] (T271 PR B, OD227 point 7, INVARIANTS HP1): the type itself lives in the `falloc` crate (FA1)
//! and is re-exported here, so no kernel path changes. What stays here is what only the kernel's allocator decides: the stated order of a block and
//! the rule a debug kernel's allocator applies to a run of frames.

pub use falloc::chunkvec::*;

/// The stated order (OD227 point 7, INVARIANTS HP1): no long-lived kernel table grows as one block of more than 2^`BLOCK_ORDER` frames. A
/// debug kernel's allocator panics at a run above it outside `heap::transient` (`kernel/src/heap.rs`).
pub const BLOCK_ORDER: usize = 4;

/// What a debug kernel's allocator finds wrong with a run of frames (`kernel/src/heap.rs`, `run_rules`; OD227).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RunBreak {
    /// Above the stated order outside `heap::transient`: a table that grows as one block (point 7).
    AboveOrder,
    /// A class-R run larger than the headroom's low mark where `JOBS` cannot be taken: paid from the headroom alone, it could be refused while the
    /// commit has room (point 3).
    BeyondHeadroom,
}

/// The rules of a run of `order` (2^order frames): `transient` (inside `heap::transient`), `class_r` (a refusable allocation), `may_take_jobs`
/// (the hart may enter the ledger's gate, so a shortfall is charged at once), and the headroom's low mark in frames. Every run of the stated order or
/// less passes when the low mark is at least a block's frames.
pub fn run_rule(
    order: usize,
    transient: bool,
    class_r: bool,
    may_take_jobs: bool,
    headroom_low: usize,
) -> Result<(), RunBreak> {
    if order > BLOCK_ORDER && !transient {
        return Err(RunBreak::AboveOrder);
    }
    if class_r
        && !may_take_jobs
        && 1usize
            .checked_shl(order as u32)
            .is_none_or(|n| n > headroom_low)
    {
        return Err(RunBreak::BeyondHeadroom);
    }
    Ok(())
}

// (the block `falloc` sizes a `ChunkVec`'s leaves by is the stated order's run: the two cannot drift apart)
const _: () = assert!(BLOCK_BYTES == 4096 << BLOCK_ORDER);

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_run_rules() {
        let low = 512;
        for order in 0..=BLOCK_ORDER {
            for (t, r, j) in [
                (false, true, false),
                (false, true, true),
                (true, false, false),
            ] {
                assert_eq!(run_rule(order, t, r, j, low), Ok(()), "order {order}");
            }
        }
        assert_eq!(
            run_rule(BLOCK_ORDER + 1, false, true, true, low),
            Err(RunBreak::AboveOrder)
        );
        assert_eq!(run_rule(BLOCK_ORDER + 1, true, true, true, low), Ok(()));
        assert_eq!(
            run_rule(9, true, true, false, low),
            Ok(()),
            "512 frames: at the mark"
        );
        assert_eq!(
            run_rule(10, true, true, false, low),
            Err(RunBreak::BeyondHeadroom)
        );
        assert_eq!(
            run_rule(10, true, true, true, low),
            Ok(()),
            "it charges itself"
        );
        assert_eq!(run_rule(10, true, false, false, low), Ok(()));
        assert_eq!(
            run_rule(80, true, true, false, low),
            Err(RunBreak::BeyondHeadroom)
        );
        assert!(BLOCK_BYTES / 4096 <= low);
    }
}
