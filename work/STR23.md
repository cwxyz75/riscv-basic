---
id: STR23
kind: slice
title: "Kernel: fork works for a process with a private mapping of a disk file. A SNAPSHOT of a private copy is allowed with a pager above it, as it is over a /tmp file"
area: kernel
horizon: long
complexity: M
change_risk: H
epic: streams
blocked_by: [STR16, STR20, T390]
refs: [STR0, STR3, STR16, STR20, DL4, OD446, KERNEL-V1-SPEC, INVARIANTS, SYSCALLS]
---

**The owner's decision** (2026-12-21, OD446). The design and its traps are section 10.3 of `docs/records/ipc-vmo-review-2026-12-21.md`.

**The spec text is approved** (owner, 2026-12-21, OD447). This ticket's PR appends the amendment "a snapshot of a private copy of a file" from `docs/records/spec-drafts-2026-12-21.md` to the end of the spec, word for word, with its approval paragraph. Nothing else in a spec changes.

## Today

A process that has mapped a disk file `MAP_PRIVATE` and writable cannot `fork`: ENOMEM. `fork` clones the region with SNAPSHOT (`by_ceiling`, `libc/src/fork.rs`), and `child_check`
(`kcore/src/aspace.rs`) refuses a SNAPSHOT of anything with a pager in its chain. Read by two reviewers, not run. The same program works on `/tmp`.

The reason given in the code is that the pager's pages would move into a hidden node the pager cannot reach. That is true of the pager's own VMO. A private copy's own written pages are all that would move.

## The meaning

*A SNAPSHOT of a private copy of a file fixes the pages the copy has written. A page neither side has written is still the file's, and follows it, for both.* A copy of a `/tmp` file behaves so today.
Zircon's `ZX_VMO_CHILD_SNAPSHOT_MODIFIED` is the same.

## The change

1. `child_check` refuses a SNAPSHOT only if the **source itself** has a pager. The hidden node and the new child take the source's `pager_above`: `place_hidden` sets false today, and `child_attach` sets it for
   PRIVATE only. The field's comment and INVARIANTS follow; the bit is still set once, when the link is made.
2. **By region only.** `process_clone_region` is the one way in. `file_copy` has no SNAPSHOT flag and `vmo_create_child` takes no File, so STR20's rule about handles stands.
3. **The new child is a holder of the file** (T390's fix), or the server lets the file go while the forked child still needs its pager.

## The traps

- **The shallow plan.** `copy_window` leaves out a VMO with `pager_above`. Lift that, or each `fork` after the first adds a layer to the chain.
- **Walks from the file down.** Reclaim, a cut and a supply take the file's frames out of every mapping below. A hidden node has no mapping and may shadow a page. This has never been met under a pager: the
  reverse-map model must cover it.
- **Swap.** A hidden node's page that goes out keeps an entry in its index (`PageMap::swap_out`), so a climb must stop there and never ask the pager for a page the file never held. Pin it with a test.
- **STR16's marks** are on the file's own index only. A hidden node never holds one: assert it.
- **Unchanged, and say so in the PR:** the job rule, the charge (the child whole, the hidden node for its frames), the code-creation marks, the dirty trap, and what a pager's death does.

No lock, wait or walk is added. Census boot only if a take moves.

**ABI: a minor bump** (the owner's reading, 2026-12-21): a SNAPSHOT that was refused (and a `fork` that failed with ENOMEM) now succeeds,
a relaxation. The version history says so.

## Acceptance

Write each first and watch it fail.

- **Host, model:** a family with a pager at its root and SNAPSHOTs of its copies, under random writes, supplies, reclaim, swap, cuts and releases in every order. Each member reads its own writes as of the snapshot
  and the file's present page elsewhere. The ledger audits. `outside` equals a recount.
  **Mutation checks:** leave the bit off the hidden node; leave the child uncounted; treat a swapped entry in the hidden node as absent.
- **Suite, on a disk file and on `/tmp` alike:** `fork_with_a_private_file_mapping` (a C case beside `fork.c`): map, write, fork; neither side sees the other's later writes; an unwritten page read after a reclaim
  comes from the pager; the parent exits first and the child still reads; then the server hears NO_HOLDERS once. `a_cut_under_a_forked_private_mapping`. `a_hundred_forks_do_not_deepen_the_chain`.
- STR20's list of differences between two Files loses `fork`. One narrowed one-hart boot, and the four-hart one. **Fable review.**
