---
id: NR3
kind: slice
title: "pager_supply whose destination becomes held after some pages moved waits inside the call for that holder, lending it priority, and resumes where it stopped"
area: kernel
horizon: long
complexity: M
change_risk: H
epic: no-retry
blocked_by: [NR2]
refs: [NR0, NR2, OD419, OD283, OD284, T335, SYSCALLS, CONCURRENCY]
---

## Today

- `pager_supply` moves pages in batches. The path is `ksys/src/pager.rs:494-525` `pager_supply_finish`, then
  `kcore::vmofam::supply_held` (`kcore/src/vmofam.rs:802`), then `supply_batches` (:827), in batches of `SUPPLY_STEP`.
- Each batch is three steps:
  1. `supply_out`, under the source family's lock;
  2. `supply_in`, under the destination family's lock, where `held_off(dst)` answers Busy (`kcore/src/aspace.rs:4323`);
  3. `supply_back`.
- The destination family's lock is let go between batches. While it is down, a writeback walk (`pager_writeback_begin`) or a range
  call can start on the destination.
- If the destination is held at the first batch (`n == 0`), the fence need is posted and the call is remade once the holder ends.
  After NR2 that is true for a range holder as well as a walk.
- If it is held after some pages have moved (`n > 0`), the call answers RETRY (pager.rs:503-508), the one RETRY OD284 (2) kept. A
  remake is not possible here, because the source pages already moved are holes now. `supply_end(src)` runs inside `supply_held`,
  then `fence::ended([src])` runs after the section (`kernel/src/user/calls.rs:1662`).

## The change

1. **Wait inside the call, not by remaking it.** When `supply_in` finds the destination held with `n > 0`:
   - Leave the source's `WALK_SUPPLYING` mark up. The supply is still in progress.
   - End the destination's section with nothing of this batch applied. `supply_back` returns the batch's pages to the source, as a
     failed batch does now.
   - Take the destination's need (`held_refused`, from NR2), and sleep in `user::fence::wait(need)` with no lock held.
   - Then resume `supply_batches` from `done`. Keep the loop state (`done`, the source walk record, the `Ending`) on the call's own
     frame, in a `SupplyCursor` that the batches loop already almost is.
   - Do not go back through `dispatch_and_retry`.
2. **Lending is chained, which is wanted.** The source's sleepers lend to the supplier, and the supplier now lends to the
   destination's holder. The chain has two edges, well under `MAX_DONATION_DEPTH`. Nothing that holds the destination needs the
   source, so no cycle can form. A `Cycle` or `TooDeep` refusal from the graph is counted in `DONATIONS_REFUSED` and the wait goes on
   without the lend, as the fence's waits do now.
3. **What a resumed batch answers.** After the wait, each later batch answers what a fresh `pager_supply` of the remaining pages would
   answer at its first batch:
   - the destination was destroyed: BAD_HANDLE or the gone status `supply_in` gives;
   - it shrank below the range: the pages past the end are not supplied, and the answer is the one `supply_in` gives for them;
   - and so on for the other first-batch answers.
   The pages already moved stay moved. Their waiters were woken by the `Ending` of the batches that moved them. Write this into
   `SYSCALLS.md` `pager_supply`: "a supply held off part-way waits and goes on; the pages it moved before stay supplied".
4. **Kills.** If the supplier is killed while it waits, it ends its source walk (`supply_end`, then `fence::ended([src])`) on its
   way out, so the source's sleepers are woken. The pages moved stay moved, and the rest stay with the source.
5. **No lock is held across the sleep, and no lock is new.**

## Acceptance

- **Host:** `ksys/tests/pager_calls.rs` gains a supply of several batches whose destination gets a holder after the first batch.
  - The model's call reports "waiting on the destination's holder", then resumes after the holder ends.
  - Every page ends up supplied exactly once, and the source's sleepers are woken once, at the supply's end.
  - Mutation check: resume from 0 instead of `done`, and the model sees a page supplied twice.
- **Suite:** `a_supply_held_off_part_way_waits_and_finishes`.
  - A pager supplies 4 MiB to a VMO.
  - A second thread starts a `pager_writeback_begin` on that VMO after the supply's first batch. A test hook in the batch loop, used
    only by the suite, makes the order certain.
  - The supply returns OK after the writeback's walk ends, and every page reads back right.
  - A variant runs a `vmo_decommit` of the destination's tail instead, and the supply answers what step 3 says.
- **Docs:** SYSCALLS.md `pager_supply` loses its last RETRY. Change the error list, the work class ("may wait for a holder of the
  destination"), and the status table's mention of T335 C.
- **Lock census and Fable review** (NR0).
