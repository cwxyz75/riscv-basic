---
id: IOL6
kind: slice
title: "A domain's I/O window is the top half of Sv39x4 (1 TiB), with an allocator whose memory follows use"
area: drivers
horizon: long
complexity: H
change_risk: H
epic: io-limits
blocked_by: [IOL5]
refs: [IOL0, OD406, OD410, IOMMU-SPEC, T177, IO3, IO8]
---

## Today

- `kcore/src/iodomain.rs:65` `IO_WINDOW_PAGES` 2^18 (1 GiB): a device has at most 1 GiB mapped at once, whatever the machine. The storage:
  `iommucore/src/iova.rs` keeps two bitmaps (live and pending) over the whole window, sized at creation (`Iova::new(IO_BASE >> PAGE_SHIFT,
  IO_WINDOW_PAGES)`, `iodomain.rs:1359`; 32 KiB each), charged in `DOMAIN_BYTES` (`:598`). The T177 rule: release and complete
  allocate nothing. SYSCALLS.md rows l.365-366 `capped(IO_WINDOW_PAGES)`. I/O addresses are 41 bits (Sv39x4) and `IO_BASE` is 2^40,
  so the addressable window is 2^28 pages.
- **The allocator scans from page 0** (scan review, 2026-12-16): `Iova::alloc` (`iommucore/src/iova.rs:124`) starts its lowest-fit
  search at `i = 0` on every call. `set_bits` and `all_bits` (`:177,189`) go a bit at a time. Alloc, release and complete each cover
  their whole run in one `IODOM` hold (`kcore/src/iodomain.rs:2603,2797,2840`).
  - Today 4200 maps of 64 pages cost about k words at map k.
  - Over a 2^28-page window (8192 chunks, 4M words) a map would scan every made chunk.
- The DMA memory backstop is already RAM-derived (`kcore/src/limits.rs:49`, `dma_total_pages = RAM / 16`) and the job's `IO_PAGES`
  limit bounds mapped pages; only the window is a fixed figure. IOMMU-SPEC 3.3, 4.6 and 5.3 are amended by OD410.

## Solution

1. `IO_WINDOW_PAGES` = 2^28 (every address from `IO_BASE` to 2^41 - 1: hardware). The interrupt window (IOL5) stays at its bottom.
2. **`Iova` becomes chunked bitmaps with summaries** (`iommucore::iova`; nothing here allocates, so the T177 rule holds).
   - The window is cut into chunks of 2^15 pages (128 MiB). A chunk is `{ live: [u64; 512], pending: [u64; 512], free: u32,
     longest: u32, lead: u32, tail: u32 }`:
     - `free` counts its pages that are neither live nor pending;
     - `longest` is its longest free run, `lead` the free run at its start, `tail` the one at its end.
   - The allocator holds:
     - a `Vec` of the chunks made so far, indexed by chunk number. Chunks are made only above the highest made one, so the `Vec`
       is dense;
     - `room: [u64; 128]`, a bit per possible chunk (8192), set when the chunk is made and has `free > 0`;
     - `lowest`, a hint: no page in a chunk below it is free.
   - **Lowest fit of `n` pages** starts at `lowest` and takes the set bits of `room` in order (`trailing_zeros`, a word at a time):
     - In a chunk with `longest >= n`, it searches the chunk's 512 words for the first run of `n`.
     - Otherwise a run may start in the chunk's `tail` and continue through whole free chunks (`free == 2^15`) into the next chunk's
       `lead`. That is tested from the summaries alone, and only those chunks' words are touched.
     - If no made chunk fits, the run goes into fresh chunks above the highest made one (it may start in that chunk's `tail`).
     - The run found is the lowest one, as today: chunks below `lowest` have no free page, and a chunk is skipped only when its
       summaries say no run of `n` can start in it.
     - Lowest fit and determinism (IOMMU-SPEC 4.6) are unchanged.
   - **Summaries are recomputed only for the chunks a call touched** (at most `pages.div_ceil(2^15) + 2`, 512 words each):
     - alloc lowers `free`, recomputes `longest`, `lead` and `tail`, clears the `room` bit at `free == 0` and moves `lowest` up
       past full chunks (the `room` scan);
     - complete raises `free`, recomputes the summaries, sets the `room` bit and lowers `lowest` to the chunk when it is below;
     - release moves pages from live to pending: no summary changes, because a pending page is not free.
   - **Word-at-a-time bits.** `set_bits`, `clear_bits` and `all_bits` work on whole words with masks for the two ends: a run of `n`
     pages costs `n / 64 + 2` word operations.
   - The allocator keeps a `steps` counter of words and summaries it examined (public, for the tests and the model).
3. **Chunks are made only when nothing fits, outside `IODOM`.**
   - `iodomain_map` first tries `Iova::alloc(pages)` under `IODOM` with the chunks that exist, which allocates nothing.
   - Only if that answers `NeedChunks` (no run of `pages` in the made chunks) does the map:
     - let `IODOM` go;
     - allocate the most fresh chunks any run of `pages` could need, `pages.div_ceil(2^15) + 1`, and the room in the `Vec`,
       charged to the domain's job in kernel bytes (a refusal is NO_MEMORY or QUOTA like any map's);
     - take `IODOM` again and call `Iova::alloc_with(pages, &mut Spare)`, which uses existing chunks if a fit appeared meanwhile and
       otherwise takes what the run needs from the spares;
     - free the unused spares after `IODOM` is dropped.
   - So a map that fits in made chunks makes no allocation (today's cost).
   - `alloc_with` cannot need more than it was given: whatever another map did meanwhile, a run above the highest made chunk needs
     at most `pages.div_ceil(2^15) + 1` fresh chunks. So the second hold never fails for chunks and nothing loops (CONCURRENCY.md).
     It fails only when the window is exhausted, which is NO_MEMORY as today.
   - Release and complete only clear bits in chunks that exist: they allocate nothing (the T177 rule holds).
   - Chunks live until the domain's destruction frees them (a range whose fence was abandoned keeps its pending bits and its chunk,
     IOMMU-SPEC 6.4).
4. `iommucore::iopt` (Sv39x4) already covers 2^41: tests at high addresses only.
5. ABI: `IO_WINDOW_PAGES` changes: an ABI minor bump (with IOL5's if they merge into the epic before a release of the ABI, else its own).

## Acceptance check (written first)

- Host (run once): `iommucore` iova tests: on a 2^28-page window, allocations of 1, 2^15 - 1, 2^15 + 7 and 4096 x 64 pages are lowest
  fit, cross chunk edges, and the allocator holds memory only for the chunks touched; release and complete run under a global allocator
  that fails every allocation (the T177 harness) and succeed. Fails today (the window is 2^18 pages and the bitmaps would be 2^28 bits).
- **Host step counts at two sizes** (run once, written first; fail today): `iommucore` iova tests read the `steps` counter.
  - The 4201st 64-page alloc after 4200 live ones examines under 600 words. Today it is about 4200, and the bound must hold equally
    after 100 live ones.
  - A 1-page alloc in a window whose first 2000 chunks are full examines at most `2000 / 64 + 600` words, since the `room` bitmap
    skips full chunks.
  - A 64-page release and complete costs at most 4 word operations each.
  - A map that fits in made chunks allocates nothing: the failing global allocator is installed around it.
- Host: `kcore/tests/iodomain_model.rs`: the model maps past page 2^18 of the window; IO3 (no frame freed before its fence) holds across
  chunk edges; a map whose spare chunks are refused changes nothing.
- Suite: one 64-page DMA VMO mapped 4200 times into a domain (4200 x 64 pages = 1.03 GiB of I/O addresses; the job's `IO_PAGES` limit set
  to allow it) succeeds, the last address is beyond `IO_BASE + 2^18 pages`, and unmapping everything returns the baseline. Fails today
  with NO_MEMORY near the 4093rd map.

## Tests and docs in the same PR

The iova unit tests that assume the window size; SYSCALLS.md rows l.365-366 (the figure behind `capped(IO_WINDOW_PAGES)`; the map is still
`sliced(pages, 64)`); `abi` goldens; INVARIANTS.md IO3 and IO8 unchanged.

## Review and gates

**Fable review**, own feature PR. A new allocation step around `iodomain_map`'s `IODOM` hold (a second hold when chunks must be made):
**lock census** (one `make os-ktest-4` with `OS_CENSUS_OUT=<file>` and `scripts/lock_census.py check <file>`), said in the PR. Read
`docs/reference/CONCURRENCY.md` first. 700-1000 lines.
