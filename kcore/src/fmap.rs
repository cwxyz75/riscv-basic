//! The kernel's view of `falloc`'s [`FMap`] and [`FSet`] (KT9, T177, FA1): the types live in the `falloc` crate and are re-exported here, so no kernel
//! path changes. What stays here is what only the kernel's allocator decides: [`entry_bytes`], an entry's share of the heap as `job::charged_bytes`
//! charges it.

pub use falloc::fmap::*;
/// The one out-of-memory error of `falloc` (it was this module's `NoMem`).
pub use falloc::NoMemory as NoMem;

/// What one entry of an `FMap` whose entries (key and value together) are `entry` bytes holds of the kernel heap at most, as the allocator
/// charges it (T254, OD153 Q3): its share of the chunks. A map of `n` entries keeps at most `4n / CHUNK + 1` chunks (`remove` merges neighbours
/// that fit in half a chunk; a split leaves two halves), each a block of `CHUNK` entries (`charged_bytes` of it) and a slot of the outer vector,
/// which at most doubles (`trim` cuts its room to the chunks, `MAX_RESERVE`, and one slot for each spare chunk a `reserve` made). What every map with an entry
/// holds whatever its size (its first chunk, the spare chunks of `reserve`, the vectors' first blocks) is not an entry's: it is paid with the record that
/// owns the map (a VMO's index with the VMO's record, `job::VMO_RECORD_BYTES`). A map that shrank holds this once its owner has called `trim`.
///
/// **The spare chunks are the one holding the charge does not bound by itself.** `reserve(n)` makes `n` spare chunks, and `trim` does not free them
/// (they are the room a later insert was promised: `insert_reserved` never allocates); only the inserts that use them, and `lower_for`, do. So a map
/// holds, beyond the entries' shares, one chunk for each insert reserved and not yet made, and the owner that calls `reserve(n)` bounds `n` by what
/// its own record pays for: an operation reserves what it inserts (one to a few), and a list with many pending reserves (an object's bindings:
/// `bind_reserved`, one for each binder that has not joined) is bounded by the binders in flight.
pub const fn entry_bytes(entry: usize) -> u64 {
    let per_chunk = crate::job::charged_bytes(chunk_block_bytes(entry) as u64)
        .saturating_add(OUTER_SLOT_BYTES as u64);
    per_chunk.div_ceil(CHUNK_SHARE as u64)
}
