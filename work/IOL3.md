---
id: IOL3
kind: slice
title: "fsd's caches have no ceiling of their own: the page cache is bounded by the job and memd, no count of files, the block cache from RAM and trimmed"
area: fs
horizon: long
complexity: M
change_risk: M
epic: io-limits
blocked_by: [KLIM9]
refs: [IOL0, OD406, OD410, OD212, OD236, OD246, T322, FS-SPEC, X-MEMORY]
---

## Today

- `init/src/bin/fsd.rs:78-79` `CACHE_PAGES` 4096 (16 MiB), overridable with `CACHE_PAGES=` in the startup environment (`:2020-2024`);
  `doofs/src/cache.rs:211` `Cache::new(cap, max_files)`; `trim` keeps the cache within `cap` after every supply (`:611`).
- `fsd.rs:80-85` `CACHE_FILES` 1024: `Cache::open` refuses the 1025th file with a VMO (`cache.rs:300`, `QUOTA` to the client's `GetVmo`),
  though each VMO is already charged to fsd's job (objects and kernel bytes).
- `fsd.rs:92-93` `CACHE_BLOCKS` 512 (2 MiB of heap), overridable with `CACHE_BLOCKS=`; `doofs/src/bcache.rs:100`
  `CachedDevice::new(disk, cap)`. memd's notices do not trim it.
- A supply refused for the job's quota fails the asked pages (`cache.rs:575-583`: the mapper gets a PAGER fault) even when the cache
  holds clean pages it could drop.
- Already right and kept: memd's notices trim the page cache (`fsd.rs:659-680`, `proto/src/memd.rs:121`: half at LOW, every clean page
  at CRITICAL), and the kernel drops clean pager pages under pressure, crediting fsd's job (OD236 (1)).
- Pinned by the suite's `fsd_cache_stays_within_its_limit` (`init/src/bin/suite.rs:37245`, with `CACHE_PAGES=8`) and
  `fsd_trims_its_cache_on_low` (`:16483`), and `doofs/tests/cache.rs` (`Cache::new(100, 10)` and the like at `:317,345,362,382,435`).
- memfsd is not here: its data is in its heap, not a cache (IOL7).

## Solution

1. **The page cache has no cap of its own** (Linux's page cache; the creator pays, OD212). `Cache::new(cap: Option<usize>)`, `None` by
   default; `CACHE_PAGES=<n>` stays as a test setting. Its bounds are then fsd's job limit (whatever its ancestors allow), memd's trims
   and the kernel's reclaim of clean pager pages. `over_cap` is false with no cap. The read-ahead condition (`fsd.rs:2035`, a cache of
   at least 64 pages) holds for `None`.
2. **A refused supply drops clean pages and tries once more.** In `serve_pages` (`cache.rs:575`), when `supply` fails with
   `rt::abi::status` `QUOTA` or `NO_MEMORY`: call `trim_down` with `target = resident.saturating_sub(n)` (the oldest clean pages, never the
   page asked for: `keep`), and if it released at least one page, supply once more; then fail the pages as today. One retry, no wait
   (CONCURRENCY.md: no loop on a refusal). A cache of dirty pages only fails at once; the writeback on the commit interval cleans them.
3. **No count of files.** Delete `max_files` and `CACHE_FILES`; `Cache::open` loses its `quota` argument. A `GetVmo` the kernel refuses
   (`pager_create_vmo`: the job's objects or kernel bytes) answers the kernel's status mapped as fsd maps other kernel refusals (`QUOTA`
   to `QUOTA`, `NO_MEMORY` to `NO_MEMORY`).
4. **The block cache from RAM, trimmed under pressure.** Default `CACHE_BLOCKS` = max(512, RAM pages / 128) (0.8% of RAM: 1 GiB gives 2048
   blocks, 8 GiB 16384); `CACHE_BLOCKS=` stays. RAM pages are KLIM9's MACHINE topic, read once at start (`object_get_info`, word of the
   machine's RAM pages: `rt::sys::machine()`'s `MachineInfo::ram_pages`, KLIM9 section 4). New `CachedDevice::trim_to(target) -> usize` drops least-recently-used
   blocks that are not being read (every cached block is clean: the cache is write-through). fsd's memd handler (`fsd.rs:659-680`) trims
   it too, to `trim_target(blocks, level).max(2 * bcache::MAX_RUN)` (64 blocks: a request's run still fits). The heap memory freed is
   reused by fsd (the allocator keeps it; OD410 says so).
5. Update fsd's module doc (`fsd.rs:8`) and the comments at `:78-93`.

## Acceptance check (written first)

- Suite `fsd_cache_is_bounded_by_its_job` (new, on `DiskRig`): fsd with no `CACHE_PAGES`; a 48-page file written; fsd's job's page limit
  set with `job_set_limits` to its usage plus 16; the file read twice through its VMO, a page at a time, returns the file's bytes every
  time and the job never holds more than its limit. Fails today: past 16 pages a supply is refused and the read faults (PAGER), because
  the 4096-page cap never trims.
- Suite `fsd_maps_more_than_1024_files` (new, `DiskRig`): 1100 one-block files, each `GetVmo`'d and read through its VMO, all held at
  once. Fails today at the 1025th (`QUOTA`).
- Host (run once): `doofs/tests/cache.rs`: a `Pages` double that refuses one supply with `QUOTA` while clean pages are resident: the request
  is served and the oldest clean page is gone; with dirty pages only the request fails and no dirty page is dropped.
  `doofs/tests/bcache.rs`: `trim_to` drops the oldest blocks and none being read.
- `fsd_cache_stays_within_its_limit` and `fsd_trims_its_cache_on_low` still pass unchanged.

## Tests and docs in the same PR

`doofs/tests/cache.rs` constructors (`Cache::new(100, 10)` becomes `Cache::new(Some(100))`) and any test of the files cap
(`grep -n max_files doofs/tests`); `docs/reference/TEST-TOOLS.md` rows for the two suite tests. No SYSCALLS or INVARIANTS change.

## Review and gates

Default review. No kernel locking: no lock census. 300-450 lines.
