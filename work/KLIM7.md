---
id: KLIM7
kind: slice
title: "Swap: 32 areas of up to 2^34 slots each, a summarised bitmap in HP1 blocks, the slot map charged to the attaching job"
area: kernel
horizon: long
complexity: H
change_risk: H
epic: kernel-limits
blocked_by: []
refs: [KLIM0, OD406, OD407, T324, OD254, OMM1, LGS2, S6-SPEC, KW1, HP1, docs/reference/CONCURRENCY.md]
---

**What.** OD407 (7). The machine may have as many swap areas as Linux (`MAX_SWAPFILES`, 32). An area may be as large as its slot
encoding allows, 2^34 slots, which is 64 TiB of 4 KiB pages. A claim takes a bounded number of steps whatever the area's size. The
slot map's memory is charged to the job that attaches the area.

## Today

**The area count.**
- `SWAP_AREAS_MAX = 8` (`kcore/src/swapmap.rs:32`) sizes `SwapMap.places: [Place; 8]` (`:164-175`), and `abi::swap::AREAS_MAX = 8`
  (`abi/src/lib.rs:1509`).
- `kcore/src/swap.rs:331-340` has the statics `AREA_IDX`, `AREA_GEN` and `AREA_NO` of `AREAS = 8`, with a `const` assert.
- The comment at `aspace.rs:3564` assumes 8.

**The slot count.**
- `SWAP_SLOTS_MAX = 2^22` (`kcore/src/job.rs:578`, checked at `:900`), and `abi::swap::SLOTS_MAX` (`abi/src/lib.rs:1507`).
- The place's state word is `gen << 45 | id << 25 | present << 24 | alive << 23 | uses(23 bits)` (`swapmap.rs:4`; `USES_BITS 23` at
  `:104`).
- `uses` counts the slots in use **and** the operations in flight, so an area of more than about 2^23 slots would overflow it.

**The claim.** `alloc` scans the bitmap linearly from a hint (`swapmap.rs:358-396`): up to 65,536 words in one claim at 2^22 slots.

**The bitmap.** The kernel's store makes one block per area (`kernel/src/kmem.rs:1210-1230`): 512 KiB at 2^22 slots, one block above
HP1's 64 KiB.

**The slot encoding.** A slot is `area << 40 | local` (`job.rs:574-576`), and an area's number is below 2^20 (`:900`).

**Documents.** SYSCALLS.md `swap_attach` (`:1443-1450`: "`slots` (1 to 2^22)").

## The design

### 1. Areas: 8 → 32

- `SWAP_AREAS_MAX` and `abi::swap::AREAS_MAX` become **32**.
- `swap.rs`'s three statics become `[_; 32]`.
- `find` stays a linear scan of 32 places: constant work.

### 2. Slots: up to 2^34 per area

- `SWAP_SLOTS_MAX` and `abi::swap::SLOTS_MAX` become 2^34. This is an encoding figure: the state word below counts up to 2^35 uses
  (the slots in use, plus the operations in flight).
- Pack the state word again: `gen(7) << 57 | id(20) << 37 | present << 36 | alive << 35 | uses(35)`. That is 7 + 20 + 1 + 1 + 35 = 64
  bits.
- **Seven bits of generation are enough.** The generation only guards a place's reuse by a different area, because `attach` refuses an
  area number that was attached before, alive or dead ("Exists"). So one id never meets a stale use of itself. Say this in the module
  comment.

### 3. The bitmap: in blocks, with a summary

- `SwapStore` gives out the bitmap in blocks of at most 64 KiB (HP1). `words(i) -> &[AtomicU64]` becomes `word(i, w) ->
  Option<&AtomicU64>`, over a directory of blocks made at the attach.
- Add a **64-ary summary tree**. Level k has one bit per word of level k-1 that has a free bit.
  - A claim sets the leaf bit by compare-and-swap. If the word becomes full, it then clears the summary bits on the path, with
    `fetch_and`, from the bottom up, stopping at the first level whose word still has another bit set.
  - A free clears the leaf bit, then sets the summary bits on its path with `fetch_or`.
  - A summary bit that is stale and set costs only a look. A clear bit with a free slot under it cannot persist: the free that made the
    slot free sets its path after the leaf.
- A claim descends at most `ceil(log64(slots))` levels (6 at 2^34), starting from the hint.
  - When the descent finds a set summary bit over a full word (a race), it starts again from the root, at most 3 times. Then it answers
    `None`, as a full area does today.
  - The work is bounded (KW1): at most 4 × 6 words a claim.

### 4. The charge

- The bitmap and its summary (`slots/8 × 64/63` bytes, rounded up to the blocks) are charged as `KernelBytes` to the job of the
  `swap_attach` caller, the holder of the swap resource. The area's death credits them when the bitmap is freed.
- Today they are unpoliced kernel memory. The use in `ksys/tests/create_calls.rs`'s list of unpoliced charges (`resource_swap`) stays
  for the swap resource itself.
- At 2^34 slots the map is 2 GiB, which a quota rightly refuses.
- **No lock for the charge.** It goes through the job ledger's counters and per-hart stock, which take no lock (OD313, J1), and the
  credit likewise. The bitmap's blocks are allocated before the place is reserved, with no lock held, as the map's memory is today
  (`Jobs::swap_attach`, `kcore/src/job.rs:896-916`).
  - The kernel makes the charge through `jobs.at(...)`, which enters the ledger's gate, as every charge in a call does.
  - `swap_attach`'s path may not enter the gate today, and then the gate is a new take on that call path. So the lock census
    **applies**: run it.
- A refusal is QUOTA or NO_MEMORY at `swap_attach`, with nothing changed.

## Acceptance check (written first)

**Host, `kcore/tests/swapmap_*`:**
- `thirty_two_areas_attach_and_the_33rd_is_exists`: today the 9th is refused.
- `an_area_of_2_pow_30_slots_claims_in_bounded_steps`: count the words a claim touches; at most 24. Today an area above 2^22 slots is
  `Invalid`, and the scan is linear.
- `uses_do_not_overflow_at_2_pow_24_slots_in_use`: today the count overflows at 2^23.

**Loom:** the existing swapmap model, with the new word and the summary's race (a claim and a free of a word's last bit). Negative
control: the feature `fault-swap-summary-before-leaf` sets the summary before the leaf is freed. The model must find the lost free
bit: a claim answers `None` while a slot is free.

**Suite:**
- The `swap_attach` argument test (`:15539-15620`) gains: 2^30 slots accepted, and 2^34 + 1 INVALID_ARGS.
- `thirty_two_swap_areas_attach`, with small areas.

## Tests and documents to update in the same PR

- SYSCALLS.md `swap_attach`: the slot range, the number of areas, the charge.
- The `abi::swap` doc comments.
- INVARIANTS: the swap rows (the uses count, the summary).
- TEST-TOOLS.md: the loom control.
- S6-SPEC states no figure, so no spec change.

## Review and gates

Fable review, in its own PR: it changes a lock-free state word. Lock census: **yes**, for the charge's entry into the ledger's gate on `swap_attach`'s path. The state word itself takes no lock. Size: 500-800 lines.
