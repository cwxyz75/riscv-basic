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
- **Scans that 2048 vectors would multiply** (scan review, 2026-12-16):
  - The route table `kcore::iovec::Vectors` has `files * num_ids * 2` routes, one table for the machine
    (`kernel/src/arch/riscv64/aia.rs:262`: 16k routes at 4 harts, 262k at 64).
  - Under `AIA` (global), these walk the whole table: `domain_gone` (`iovec.rs:1525`), `domain_leaked` (`:1543`),
    `domain_released` (`:1512`), `take_spent_term`'s `position(Spent)` and `routes_of` (`:1486,1503`; it runs once per spent route,
    so a domain's teardown is vectors x table), `settling()` (`:846`, on the grant-retry path `ksys/src/iodomain.rs:1691` and in
    `iommu.rs:1199`), `next_revoking` (`:1368`), `counts()` (`:863`) and `grant_begin`'s next-fit (`:921`).
  - `MsiIds::places_of(route)` (`kcore/src/msiid.rs:677`) decodes every identity of every hart (harts x 2047) to find the 1 to 3
    places of one route. `Vectors::end` (`iovec.rs:1423`) calls it in a loop, then again in `ask_each_hart` and `check_spent`.
  - `Vectors::retired` calls `check_spent` on the hart's interrupt path (`aia.rs:1235`): one such scan per retire, with interrupts
    off.
  - `MsiIds::take` (`msiid.rs:380`) is next-fit over up to 2047 slot decodes per allocation.
  - On the store side, every destroy walks all of a domain's vector slots, whatever was granted:
    - `disable_vectors` (`iodomain.rs:1223`), inside `destroy`'s one step-1 hold (`:2892`);
    - `vector_counts` (`:1286`, in `detach` and `abandon_counts`) and `abandon_counts`' file filter (`:3376`);
    - `finish_vectors` (`:1084`, twice).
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
   2048 / 8 = 256. Both are in `DOMAIN_BYTES`.
4. **The store walks only what is granted.**
   - `Domain` gains `granted: [u64; 32]` and `leaked: [u64; 32]` (a bit per vector each), `granted_n` and `revoking_n`. They are
     inline in the record, so `DOMAIN_BYTES` grows by 528 bytes, and nothing allocates.
   - They are set and cleared under `IODOM` at the slot's state changes:
     - Free to Granting sets the bit and counts it;
     - Revoking counts `revoking_n`;
     - the revoke's end (`vector_revoked`) clears the bit and the counts;
     - a leak moves the bit from `granted` to `leaked`.
   - `vector_counts` returns the two counts, O(1).
   - `disable_vectors`, `finish_vectors` and `abandon_counts` iterate the set bits (`trailing_zeros` over 32 words). `abandon_counts`'
     file filter tests a group's byte of `leaked`. A file frame is freed when its 8-bit group is zero in both bitmaps (a leaked
     vector's frame stays, IO8): two byte tests.
5. **Destruction's step 1 in holds of 64.** IOMMU-SPEC 10.6 orders the steps (the enable bits are cleared before the fence) and does
   not ask for one hold. `IoDomains::destroy` becomes:
   - **Hold 1:** the state becomes `Detaching`, so maps, grants and moves are refused from here on, and `claimed` is recorded.
   - **Holds 2 to k:** `disable_step(d, &mut cursor)` clears the enable bits of the next 64 granted vectors at or after the cursor and
     answers whether any are left. The cursor is a vector index the caller keeps; a revoke that ends meanwhile clears its bit, so it is
     skipped. A preemption point comes between holds.
   - **Last hold:** today's rest of step 1: the quarantine, the directory and context invalidations, the fence.
   - `ksys::iodomain`'s callers of `destroy` (the handle close, `iodomain_destroy`, the teardown) run the holds in a loop. The close
     still returns after the last hold (the device worker's share of a destruction is unchanged).
   - SYSCALLS.md's work table gains `sliced(vectors, 64)` for `iodomain_destroy` and for a domain handle's last close.
6. **The route table has indexes** (`kcore::iovec`, `kcore::msiid`; everything is sized at boot from the route count and
   `files * (num_ids + 1)`, so nothing allocates afterwards, T177; all of it is under `AIA`, the lock that already covers both
   tables).
   - **From a route to its identities.** `MsiIds` gains `link: Box<[u32]>` (one per identity, harts x (num_ids + 1)) and
     `head: Box<[u32]>` (one per vector route). Together they make a singly linked list of the identities a vector route holds.
     - It is kept in `MsiIds::set`, the one place an identity's slot changes: a slot leaving Free for `Route::Vector(n)` is pushed on
       `n`'s list, and a slot returning to Free is unlinked (lists hold 1 to 3 identities).
     - `places_of(Route::Vector(n))` walks the list, O(places). Other routes keep today's walk: they are kernel-owned and few.
     - `ask_each_hart`'s quadratic look is over that list.
   - **A free bitmap per hart.** `MsiIds` gains `free_bits: Box<[u64]>` (a bit per identity per hart, 32 words a hart). It is kept
     in `set`. `take` scans it word by word from the cursor (`trailing_zeros`): at most 33 words, not 2047 decodes. Next-fit order is
     unchanged.
   - **Per-domain lists in `Vectors`.**
     - `Vectors` gains `by_slot: Box<[DomRoutes]>`, one per device-directory slot (a `DomainId`'s low word less one), sized at boot
       from the directory's slot count. `DomRoutes` is `{ gen: u32, head: u32, count: u32, term: Option<[u64; 2]> }`.
     - `VecRoute` gains `dnext: u32` (and `dprev: u32`, for an O(1) unlink). `grant_begin` links the route, and freeing it
       (`take_spent_term`, leak) unlinks it and decrements `count`.
     - `domain_gone`, `domain_leaked` and `domain_released` walk the domain's list. `routes_of(domain)` is `count`.
     - A `DomRoutes` whose `gen` differs from the domain's is empty (a stale slot).
   - **Lists by state.** `VecRoute` gains `snext: u32`, a link for the list of its state.
     - Spent routes are a stack: pushed in `check_spent`, popped in `take_spent_term` (no `position`).
     - Revoking routes are a doubly linked list (`snext` plus `sprev`), pushed at `revoke_begin` and unlinked at `end` and `leak`.
       `next_revoking(from)` becomes "the head of the revoking list" (the `from` cursor is dropped). The drain in `ksys`
       (`ksys/src/iodomain.rs:1898`) moves to the next one when a revoke cannot complete yet, by the link.
     - Free routes are a FIFO queue (head and tail), so reuse stays delayed as next-fit made it. `grant_begin` pops it in O(1).
   - **Counters for the rest.** `settling` (revoking + dead + spent), `live` and `dead` are counters changed at each state
     change, so `settling()` and `counts()` are O(1).
   - Every link field is a `u32` route number with `u32::MAX` for none. The table grows by 16 bytes a route, charged where the table is
     today (the kernel's boot-time allocation).
7. ABI: the window layout constants move: an ABI minor bump (`abi` goldens; `abi_conformance` if it reads them). No call changes shape.

## Acceptance check (written first)

- Suite (beside `msi_granted_vector_is_delivered`, through `with_domain`): `iodomain_grant_vector` at 300 and at 2047 succeed, their
  MSI-X addresses are pages 300 and 2047 of the window, a message to vector 2047's address is delivered to its interrupt handle (the
  mechanism of `msi_granted_vector_is_delivered`), and 2048 is INVALID_ARGS; `vectors_at_baseline` afterwards. Fails today at 300.
- Host (run once): `kcore/tests/iodomain_model.rs`: the random model grants indexes up to 2047; the simulated IOMMU resolves an MSI to
  vector 2047's file; a destroy with 2048 live vectors leaves the baseline (INVARIANTS M3). Fails today.
- Suite: a destroy of a domain with 512 granted vectors keeps interrupts off no longer than a 64-page unmap slice does (the bounded-work
  rows of SYSCALLS.md's table: `iodomain_destroy` becomes `sliced(vectors, 64)`). Fails today: `disable_vectors` writes 512 files in
  one hold.
- **Host step counts at two sizes** (run once, written first as KLIM12's were; each fails today).
  - `kcore/tests/iovec_steps.rs`: `Vectors` and `MsiIds` count the route entries and identity slots they visit, through a
    `steps()` counter behind `cfg(any(test, feature = "model"))`.
    - With the table built for 1 hart and for 64 harts x 2047 identities, `domain_gone`, `domain_released` and `take_spent_term`
      of a domain with 8 routes visit the same number.
    - `retired` visits at most 3 identities.
    - `grant_begin` and `MsiIds::take` on a hart with one free identity (at the far end from the cursor) visit at most 40.
  - `kcore/tests/iodomain_model.rs`: a destroy's visits of vector slots equal its granted vectors plus a constant, at 8 and at 2048
    granted.
  - The existing model and concurrency tests run on the new lists, and a property test checks after every operation that each
    list equals what a full scan would find.

## Tests and docs in the same PR

`kcore/tests/iodomain_model.rs:138-139,730,1254` and `kcore/tests/iodomain_concurrency.rs:273` follow the constant; `abi` goldens;
SYSCALLS.md (`iodomain_grant_vector`'s INVALID_ARGS at 2048, `iodomain_destroy` and a domain handle's last close `sliced(vectors, 64)`); `docs/reference/TEST-TOOLS.md` a row for `iovec_steps`; INVARIANTS.md M3 unchanged.

## Review and gates

**Fable review**, own feature PR. It changes `IODOM`-held steps' slicing (destroy's step 1 becomes several holds) and what is done
under `AIA` (the route and identity indexes): **lock census** (one `make os-ktest-4` with `OS_CENSUS_OUT=<file>` and
`scripts/lock_census.py check <file>`), said in the PR. No new lock class and no new nesting. Read `docs/reference/CONCURRENCY.md`
first. 800-1200 lines (the indexes and their property tests about 500).
