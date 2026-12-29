//! What the tree's own structures hold of the heap, which `max_meta` must never be below: the price of a block in the user heap
//! (`heapcore`) and the bytes of a node. File data (`max_bytes`) is not counted here.

use heapcore::{span_pages, CHUNK_PAGES, MEDIUM_MAX, PAGE, SIZES, SMALL_MAX};

/// The bytes of heap a block of `n` bytes commits: a small block its share of the chunk its class's spans are cut from, a medium one
/// its run's share of a chunk, a larger one its own pages.
pub(crate) fn price(n: usize) -> usize {
    if n == 0 {
        return 0;
    }
    let chunk = CHUNK_PAGES * PAGE;
    if n <= SMALL_MAX {
        let c = SIZES
            .iter()
            .position(|&s| s >= n)
            .unwrap_or(SIZES.len() - 1);
        let pages = span_pages(c);
        let blocks = (CHUNK_PAGES - 1) / pages * (pages * PAGE / SIZES[c]);
        return chunk.div_ceil(blocks);
    }
    let pages = n.div_ceil(PAGE);
    if n > MEDIUM_MAX {
        return (pages * PAGE).max(chunk);
    }
    chunk.div_ceil((CHUNK_PAGES - 1) / pages).max(pages * PAGE)
}

pub(crate) fn price_u64(n: u64) -> u64 {
    price(usize::try_from(n).unwrap_or(usize::MAX)) as u64
}
