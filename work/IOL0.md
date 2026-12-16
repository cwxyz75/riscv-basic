---
id: IOL0
kind: slice
title: "The I/O limits epic (umbrella): Linux's path figures, no counts in the file servers, caches bounded by memory, devices served to the hardware's figures"
area: fs
horizon: long
complexity: H
change_risk: M
epic: io-limits
blocked_by: []
refs: [OD406, OD410, S4-SPEC, FS-SPEC, S6-SPEC, NET-SPEC, IOMMU-SPEC, T334, T115, T117, T280, X-BUS]
---

**Purpose.** The I/O side of the limits policy (OD406: limits are memory quotas, not counts; a fixed figure stays only where it is
hardware, a wire or ABI format, or a bound on one call's work, and then it is Linux's). The choices are OD410. Today a path has at most
32 components and 1024 bytes and a link target 1024 bytes, where the C library already says `PATH_MAX` is 4096; a volume holds at most
a million nodes and 64 MiB of metadata whatever its size, and 16 indexes; a directory deeper than 4096 is called corrupt; an attribute
value is 1 KiB; fsd caches 16 MiB of file pages and 1024 mapped files whatever the machine has; volmgr looks at 16 disks; a device that
offers a smaller queue than the driver's is refused; a device has 256 vectors (MSI-X has 2048) and 1 GiB of I/O addresses (Sv39x4 has
1 TiB); memfsd's `/tmp` is 8 MiB and 8192 nodes on any machine.

**Order.** The epic runs after `kernel-limits`' KLIM9 (the machine reading), which IOL3 and IOL7 need. **IOL1, IOL2, IOL4, IOL5 and IOL6
need nothing from the other limits epics and may start before KLIM9 lands.** IOL7 also waits for LLIM1 (`libc-limits`: the heap has no
ceiling of its own) and QDEF1 (`quota-defaults`: memfsd's job has no limits of its own).

## The children, in order

| # | Item | What | Size (lines of diff) | Review | Blocked by |
|---|---|---|---|---|---|
| 1 | IOL1 | Paths: `PATH_MAX` 4096 at the C library, no component count, link targets 4095, `ENAMETOOLONG`, `pathconf` | 400-650 | default | none |
| 2 | IOL2 | doofs format 2: link targets and attribute values (4 KiB) in parts, u32 index numbers (a counter record) and no index count, depth bounded by the volume, volume ceilings from the volume, a query's work bound and resume cursor (wire), a streamed back-fill | 900-1250 | default | IOL1 |
| 3 | IOL3 | fsd: page cache bounded by the job and memd, no file count, block cache from RAM and trimmed; a bounded retry trim over two LRUs, a commit over the files that may be dirty | 450-650 | default | KLIM9 |
| 4 | IOL4 | volmgr walks every disk; queue sizes up to the device's; claim lists bounded by the per-message handle limit; interrupt roles to MSI-X | 250-400 | default | none |
| 5 | IOL5 | Kernel: 2048 vectors per device; indexes for the route and identity tables, a granted bitmap, destroy's step 1 in holds of 64 | 800-1200 | Fable, own PR, lock census | none |
| 6 | IOL6 | Kernel: the I/O window is 1 TiB, a chunked allocator with summaries (no scan from page 0), chunks made only when nothing fits | 700-1000 | Fable, own PR, lock census | IOL5 |
| 7 | IOL7 | memfsd's ceilings are tmpfs's; per-owner node lists, index sets for memfs's query | 450-700 | default | KLIM9, LLIM1, QDEF1, IOL2 |

**The scan review (2026-12-16)** put the fixes for the whole-table walks into the tickets (IOL2, IOL3, IOL5, IOL6, IOL7). Each has an
acceptance check that counts steps at two sizes and is written first.

IOL1, IOL2 and IOL4 may share one feature PR if the manager wants fewer gate runs (they touch disjoint crates); IOL5 and IOL6 each keep
their own (Fable). Feature PRs only build (OD405): each ticket's host tests are run by the engineer once, targeted, and its suite and
shell checks run at the epic gate.

**Out of this epic (owner, 2026-12-15):** blk queue depth above one request in flight, and multi-queue devices with per-hart queues.
They are throughput features, not limits: T280 keeps them.

## Figures that stay, and why (so nobody "fixes" them later)

| Figure | Where | Why it stays |
|---|---|---|
| `MAX_COMPONENT` 255 | `proto/src/file.rs:14`, `names::MAX_NAME` | Linux's `NAME_MAX` |
| `MAX_LINKS` 40 | `pathres/src/lib.rs:20` | Linux's `MAXSYMLINKS` |
| `MAX_IO` 32 KiB, `MAX_MESSAGE` 33 KiB | `proto/src/file.rs:11,13` | wire: one message's payload (S4-SPEC 7); after IOL1 the only bound on a path on the wire |
| `MAX_QUERY` 1000 | `memfs/src/lib.rs:70`, `doofs/src/attrs.rs:416` | a page of one reply; `after` is the cursor, `more` says there is more |
| `QUERY_BUDGET` 16,000 (new, IOL2) | doofs and memfs `query` | a bound on one call's work: entries examined plus parent steps; a resume cursor carries on |
| `RETRY_TRIM` 64 (new, IOL3) | `doofs/src/cache.rs` | a bound on one fault's work: the pages a refused supply's trim may try beyond the request's |
| `MAX_INDEX_VALUE` 255 | `memfs/src/lib.rs:68` | on-disk key format: an escaped value, the index number and the id fit `fsfmt::MAX_KEY` |
| `fsfmt::MAX_KEY` 600, `MAX_VALUE` 1100 | `fsfmt/src/lib.rs:33-34` | on-disk node format (two records fit a 4 KiB node); long values are split into records (IOL2) |
| `MAX_PCI_ENTRIES` 256 | `proto/src/devmgr.rs:163` | hardware: bus 0 has 32 devices of 8 functions, and only bus 0 is enumerated (bridges are X-BUS, T276) |
| blk ring `ENTRIES` 32, `MAX_DATA` 1 MiB, `MAX_ATTACHES` 32; `MAX_IO_SECTORS` 256 | `proto/src/blk.rs:20,39,258,264` | the wire format of one client ring and one request (OD380, OD383), and a bound on driver-owned memory one connection pins; one request is in flight (T280) |
| doofs `RESERVE`, `AHEAD_*`, `MAX_SUPPLY`, `MAX_RUN`, `MAX_RESTARTS` | `doofs/src/lib.rs:45`, `init/src/bin/fsd.rs:94-98`, `doofs/src/cache.rs:50`, `doofs/src/bcache.rs:32-34` | a reserve, and tuning and work bounds per call |
| `FileState` 40-bit size | `proto/src/file.rs:206` | superseded by OD394's kernel streams; not touched here |

## How each is checked

IOL1: `ctest paths` (a Linux host's transcript) on memfsd and on doofs, and `proto`/`pathres` host tests. IOL2: the memfs/doofs
differential with long targets, 4 KiB attributes and 20 indexes, the power-cut harness, fsck findings, a 5000-deep tree. IOL3: two suite
tests on a `DiskRig` (a job-bounded cache, 1100 mapped files) and host cache tests. IOL4: the pure discovery loop over 40 devices, a disk
with a 4-entry queue, wire tests. IOL5 and IOL6: suite tests on a device domain, the iodomain model, the iova host tests, the step counts of the route and identity
indexes and of the iova search, the lock census.
IOL7: the suite on the default 256 MiB machine (`OS_RAM`, `scripts/os_boot_test.py:1505`).

## Done

Every child merged and the epic gate green on the pull request into `main` (the kernel-only boots at one, two and four harts cover
IOL5 and IOL6). The manager closes the children and this item, strikes the parts of T334, T115 and T117 that name IOL1 and IOL2 as
their fixer (each has a dated note), and adds the X-BUS note's "done" date.
