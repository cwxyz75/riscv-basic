---
id: IOL5
kind: slice
title: "A device has MSI-X's 2048 vectors, not 256"
area: drivers
horizon: long
complexity: M
change_risk: H
epic: io-limits
blocked_by: []
refs: [IOL0, OD406, OD410, IOMMU-SPEC, OD165, OD166, T280]
---

## Today

- `kcore/src/iodomain.rs:67` `IO_VECTOR_PAGES` 256 (the interrupt window at the bottom of every domain's I/O window: page k is vector
  k) and `kcore/src/limits.rs:110` `VECTORS_PER_DEVICE` 256 (the same figure as a backstop). The storage behind it: `domain_lists`
  pre-sizes `vectors` to 256 slots (`iodomain.rs:1316-1325`); `FILE_FRAMES` = 256 / 8 = 32 file-frame slots (`:71-72`); the MSI page table
  is one frame of 256 16-byte entries (`MsiWindow::new(IO_BASE, 8)` at `:1373`, `MsiTable` in `iommucore/src/msi.rs:160-200`, whose
  `entry_addr` INVARIANT says "files <= 256"); `DOMAIN_BYTES` charges them (`:593-605`); `vector_grant` refuses `index >=
  IO_VECTOR_PAGES` (`:3091`); creation's loops run over 256 (`:1086,1096`). `IO_DMA_PAGES = IO_WINDOW_PAGES - IO_VECTOR_PAGES` (`:69`).
- MSI-X tables have up to 2048 entries (`pcicore` `TABLE_SIZE_MASK` 0x7ff); `pcicore::claim` entry `n + 1` is queue n.
- SYSCALLS.md `iodomain_grant_vector` (l.1099, "INVALID_ARGS (`index` 256 or more)") and the work table's `iodomain_destroy` row (l.367,
  "capped(vectors)"); IOMMU-SPEC 3.3, 5.3 (l.382, l.409), 8.2 (l.562-564), 8.3 (l.597-601), amended by OD410.

## Solution

1. `IO_VECTOR_PAGES` = 2048 and `VECTORS_PER_DEVICE` = 2048 (hardware: the largest MSI-X table). The DMA part of the window starts at
   `IO_BASE + 2048 pages` (8 MiB in); `IO_DMA_PAGES` follows from the constants.
2. **The MSI page table is 32 KiB**: 2048 entries of 16 bytes, eight physically contiguous frames, allocated at domain creation as one
   order-3 block of the buddy allocator (creation already makes contiguous allocations, SYSCALLS.md l.391; the block is 32 KiB-aligned,
   which meets the flat table's rule: entry k at the table's base plus 16k, the base in `msiptp.PPN`) and charged to the domain's job in
   kernel bytes with the domain. `MsiWindow::new(IO_BASE, 11)` (2^11 files); `msi.rs`'s index bound and the INVARIANT comment go to 2048;
   `MsiTable::new` clears the 2048 entries. The address mask written into the device context covers 11 bits.
3. **Vector slots pre-sized** to 2048 at creation (`try_reserve_exact` as today: a grant allocates nothing under `IODOM`); file-frame slots
   2048 / 8 = 256. Both are in `DOMAIN_BYTES`. No lock is taken anywhere it was not.
4. **Destruction and creation in slices.** `iodomain_destroy` revokes vectors in slices of 64 with a preemption point between slices, as
   it unmaps pages (`sliced(vectors, 64)`); creation's loops over the window (`:1086,1096`) likewise.
5. ABI: the window layout constants move: an ABI minor bump (`abi` goldens; `abi_conformance` if it reads them). No call changes shape.

## Acceptance check (written first)

- Suite (beside `msi_granted_vector_is_delivered`, through `with_domain`): `iodomain_grant_vector` at 300 and at 2047 succeed, their
  MSI-X addresses are pages 300 and 2047 of the window, a message to vector 2047's address is delivered to its interrupt handle (the
  mechanism of `msi_granted_vector_is_delivered`), and 2048 is INVALID_ARGS; `vectors_at_baseline` afterwards. Fails today at 300.
- Host (run once): `kcore/tests/iodomain_model.rs`: the random model grants indexes up to 2047; the simulated IOMMU resolves an MSI to
  vector 2047's file; a destroy with 2048 live vectors leaves the baseline (INVARIANTS M3). Fails today.
- Suite: a destroy of a domain with 512 granted vectors keeps interrupts off no longer than a 64-page unmap slice does (the bounded-work
  rows of SYSCALLS.md's table: `iodomain_destroy` becomes `sliced(vectors, 64)`).

## Tests and docs in the same PR

`kcore/tests/iodomain_model.rs:138-139,730,1254` and `kcore/tests/iodomain_concurrency.rs:273` follow the constant; `abi` goldens;
SYSCALLS.md (`iodomain_grant_vector`'s INVALID_ARGS at 2048, `iodomain_destroy` `sliced(vectors, 64)`); INVARIANTS.md M3 unchanged.

## Review and gates

**Fable review**, own feature PR. It changes `IODOM`-held steps' slicing: **lock census** (one `make os-ktest-4` with
`OS_CENSUS_OUT=<file>` and `scripts/lock_census.py check <file>`), said in the PR. 300-500 lines.
