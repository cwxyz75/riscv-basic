//! The kernel's view of `falloc`'s [`FMap`] and [`FSet`] (KT9, T177, FA1): the types live in the `falloc` crate and are re-exported here, so no kernel
//! path changes. What stays here is what only the kernel's allocator decides: [`entry_bytes`], an entry's share of the heap as `job::charged_bytes`
//! charges it.

pub use falloc::fmap::*;
/// The one out-of-memory error of `falloc` (it was this module's `NoMem`).
pub use falloc::NoMemory as NoMem;

/// What one entry of an `FMap` whose entries (key and value together) are `entry` bytes holds of the kernel heap at most, as the allocator
/// charges it (T254, OD153 Q3): its share of the chunks. A map of `n` entries keeps at most `4n / CHUNK + 1` chunks (`remove` merges neighbours
/// that fit in half a chunk; a split leaves two halves), each a block of `CHUNK` entries (`charged_bytes` of it) and a slot of the outer vector,
/// which at most doubles (`reserve` and `trim` keep its room within twice the chunks and `MAX_RESERVE`). What every map with an entry holds
/// whatever its size (its first chunk, a spare chunk `reserve` keeps, the vectors' first blocks) is not an entry's: it is paid with the record that
/// owns the map (a VMO's index with the VMO's record, `job::VMO_RECORD_BYTES`). A map that shrank holds this once its owner has called `trim`.
pub const fn entry_bytes(entry: usize) -> u64 {
    let per_chunk = crate::job::charged_bytes(chunk_block_bytes(entry) as u64)
        .saturating_add(OUTER_SLOT_BYTES as u64);
    per_chunk.div_ceil(CHUNK_SHARE as u64)
}
