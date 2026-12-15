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
- The DMA memory backstop is already RAM-derived (`kcore/src/limits.rs:49`, `dma_total_pages = RAM / 16`) and the job's `IO_PAGES`
  limit bounds mapped pages; only the window is a fixed figure. IOMMU-SPEC 3.3, 4.6 and 5.3 are amended by OD410.

## Solution

1. `IO_WINDOW_PAGES` = 2^28 (every address from `IO_BASE` to 2^41 - 1: hardware). The interrupt window (IOL5) stays at its bottom.
2. **`Iova` becomes chunked bitmaps.** The window is cut into chunks of 2^15 pages (128 MiB); a chunk has a live and a pending bitmap of
   4 KiB each and a count of free pages. The allocator holds a `Vec` of the chunks made so far, sorted by chunk index. Lowest fit scans
   the made chunks in order (a run may span consecutive made chunks), and if none fits, uses fresh chunks above the highest made one.
   Lowest fit and determinism (IOMMU-SPEC 4.6) are unchanged.
3. **Chunks are made only by a map, before `IODOM` is taken.** `iodomain_map` computes the most chunks a run of `pages` could need
   (`pages.div_ceil(2^15) + 1`), allocates them and the room in the `Vec` outside the lock (charged to the domain's job in kernel bytes;
   a refusal is NO_MEMORY or QUOTA like any map's), and under `IODOM` the allocator takes what the run needs from that spare set
   (`Iova::alloc_with(pages, &mut Spare)`); the unused ones are freed after `IODOM` is dropped. Release and complete only clear bits in
   chunks that exist: they allocate nothing (the T177 rule holds). Chunks live until the domain's destruction frees them (a range whose
   fence was abandoned keeps its pending bits and its chunk, IOMMU-SPEC 6.4).
4. `iommucore::iopt` (Sv39x4) already covers 2^41: tests at high addresses only.
5. ABI: `IO_WINDOW_PAGES` changes: an ABI minor bump (with IOL5's if they merge into the epic before a release of the ABI, else its own).

## Acceptance check (written first)

- Host (run once): `iommucore` iova tests: on a 2^28-page window, allocations of 1, 2^15 - 1, 2^15 + 7 and 4096 x 64 pages are lowest
  fit, cross chunk edges, and the allocator holds memory only for the chunks touched; release and complete run under a global allocator
  that fails every allocation (the T177 harness) and succeed. Fails today (the window is 2^18 pages and the bitmaps would be 2^28 bits).
- Host: `kcore/tests/iodomain_model.rs`: the model maps past page 2^18 of the window; IO3 (no frame freed before its fence) holds across
  chunk edges; a map whose spare chunks are refused changes nothing.
- Suite: one 64-page DMA VMO mapped 4200 times into a domain (4200 x 64 pages = 1.03 GiB of I/O addresses; the job's `IO_PAGES` limit set
  to allow it) succeeds, the last address is beyond `IO_BASE + 2^18 pages`, and unmapping everything returns the baseline. Fails today
  with NO_MEMORY near the 4093rd map.

## Tests and docs in the same PR

The iova unit tests that assume the window size; SYSCALLS.md rows l.365-366 (the figure behind `capped(IO_WINDOW_PAGES)`; the map is still
`sliced(pages, 64)`); `abi` goldens; INVARIANTS.md IO3 and IO8 unchanged.

## Review and gates

**Fable review**, own feature PR. A new allocation step around `iodomain_map`'s `IODOM` hold: **lock census** (one `make os-ktest-4` with
`OS_CENSUS_OUT=<file>` and `scripts/lock_census.py check <file>`), said in the PR. 500-800 lines.
