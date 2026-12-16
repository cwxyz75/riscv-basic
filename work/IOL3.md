---
id: IOL3
kind: slice
title: "fsd's caches have no ceiling of their own: the page cache is bounded by the job and memd, no count of files, the block cache from RAM and trimmed"
area: fs
horizon: long
complexity: M
change_risk: M
epic: io-limits
blocked_by: []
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
- **Walks that the cap removals would make unbounded** (scan review, 2026-12-16):
  - `trim_down` (`doofs/src/cache.rs:623`) tries up to `self.lru.len()` pages. A dirty page answers KEPT to its `decommit` syscall
    and is rotated to the newest end.
  - `writeback_all` (`cache.rs:752`), run by `flush` (`fsd.rs:1124`) at every 2-second commit and every memd notice, makes a
    `dirty_runs` query (`pager_query_dirty`) for **every** file in `writable`, dirty or not. Today `CACHE_FILES` bounds that set at
    1024.

## Solution

1. **The page cache has no cap of its own** (Linux's page cache; the creator pays, OD212). `Cache::new(cap: Option<usize>)`, `None` by
   default; `CACHE_PAGES=<n>` stays as a test setting. Its bounds are then fsd's job limit (whatever its ancestors allow), memd's trims
   and the kernel's reclaim of clean pager pages. `over_cap` is false with no cap. The read-ahead condition (`fsd.rs:2035`, a cache of
   at least 64 pages) holds for `None`.
2. **A refused supply drops clean pages and tries once more, with a bounded trim.**
   - **Two LRUs.** `Cache` keeps `ro_lru` for the pages of files never given out with WRITE (`!writable.contains(node)` when the page
     was supplied), which cannot be dirty, and `lru` for the rest. Both are stamp-ordered `BTreeMap`s as today, and each page is on
     exactly one. `set_writable(node)` moves that file's resident pages from `ro_lru` to `lru` (a walk of its `held`, once per file
     per writable `GetVmo`). Pages go back only when the file's VMO is closed.
   - `trim_down(target, budget)` takes from `ro_lru` first, then `lru`, and stops after `budget` tries.
   - In `serve_pages` (`cache.rs:575`), when `supply` fails with `rt::abi::status` `QUOTA` or `NO_MEMORY`, it calls
     `trim_down(resident.saturating_sub(n), n + RETRY_TRIM)` with `RETRY_TRIM` = 64 (a bound on one fault's work, listed in IOL0's
     table). This takes the oldest clean pages and never the page asked for (`keep`). If it released at least one page, it supplies
     once more; then it fails the pages as today. One retry, no wait (CONCURRENCY.md: no loop on a refusal).
   - A cache whose first `n + 64` candidates are dirty fails at once. The writeback on the commit interval cleans them.
   - The memd trims (`trim_to`) keep an unbounded budget (`usize::MAX`): `flush()` writes back first, and their work is the pages they
     release.
3. **No count of files.** Delete `max_files` and `CACHE_FILES`; `Cache::open` loses its `quota` argument. A `GetVmo` the kernel refuses
   (`pager_create_vmo`: the job's objects or kernel bytes) answers the kernel's status mapped as fsd maps other kernel refusals (`QUOTA`
   to `QUOTA`, `NO_MEMORY` to `NO_MEMORY`).
4. **The block cache from RAM, trimmed under pressure.** Default `CACHE_BLOCKS` = max(512, RAM pages / 128) (0.8% of RAM: 1 GiB gives 2048
   blocks, 8 GiB 16384); `CACHE_BLOCKS=` stays. RAM pages are KLIM9's MACHINE topic, read once at start (`object_get_info`, word of the
   machine's RAM pages: `rt::sys::machine()`'s `MachineInfo::ram_pages`, KLIM9 section 4). New `CachedDevice::trim_to(target) -> usize` drops least-recently-used
   blocks that are not being read (every cached block is clean: the cache is write-through). fsd's memd handler (`fsd.rs:659-680`) trims
   it too, to `trim_target(blocks, level).max(2 * bcache::MAX_RUN)` (64 blocks: a request's run still fits). The heap memory freed is
   reused by fsd (the allocator keeps it; OD410 says so).
5. **The commit writes back only the files that may be dirty.**
   - fsd keeps `maybe_dirty: BTreeSet<NodeId>`. A node goes in on:
     - a WRITEBACK notice from the pager channel (`fsd.rs:767`: the request's key is the node);
     - a READ request for a writable file (`:763`, the existing guard for a lost notice);
     - fsd's own `Cache::write` (a client's `WRITE` through the cache).
   - `writeback_all` takes the nodes of `maybe_dirty` instead of all of `writable`. A node leaves the set when its `writeback` found no
     dirty run and its last `dirty_runs` look reached the VMO's end, which re-arms the kernel's notice (SYSCALLS `pager_query_dirty`),
     or when its VMO is closed.
   - A notice can be lost to a full channel (SYSCALLS l.964). When fsd's drain of the pager channel reads a full channel's worth in one
     drain (`EXC_QUEUE_MSGS`, 128 requests), it sets `sweep_all`. The next `flush` then takes all of `writable` once and clears the
     flag.
   - `Sync`, `fsync` and `msync` take `maybe_dirty` plus the named file.
6. Update fsd's module doc (`fsd.rs:8`) and the comments at `:78-93`.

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
- **Visit counts at two sizes** (host, written first, as KLIM12's were; each fails today). In `doofs/tests/cache.rs` the `Pages`
  double counts `decommit` and `dirty_runs` calls.
  - With 1,000 and with 10,000 dirty resident pages and one clean page, a refused supply makes at most `n + 64` decommits. The clean
    page of a read-only file is the one dropped, so the request is served.
  - `writeback_all` over 1,100 writable files, one of them in `maybe_dirty`, makes 1 `dirty_runs` call, and the same over 110
    files.
  - After `sweep_all` it makes 1,100 once, then 1 again.
- `fsd_cache_stays_within_its_limit` and `fsd_trims_its_cache_on_low` still pass unchanged.

## Tests and docs in the same PR

`doofs/tests/cache.rs` constructors (`Cache::new(100, 10)` becomes `Cache::new(Some(100))`) and any test of the files cap
(`grep -n max_files doofs/tests`); `docs/reference/TEST-TOOLS.md` rows for the two suite tests. No SYSCALLS or INVARIANTS change.

## Review and gates

Default review. No kernel locking: no lock census. 450-650 lines (the two LRUs and `maybe_dirty` about 150).
