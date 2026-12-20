---
id: STR4
kind: slice
title: "Kernel: the dirty trap. The first write to a clean or new page of a trapped file VMO waits for the server to reserve room for it; a failed writeback keeps the page dirty without the server writing to itself"
area: kernel
horizon: long
complexity: H
change_risk: H
epic: streams
blocked_by: [STR2, STR3, STR7]
refs: [STR0, STR2, STR3, OD249, OD394, CONCURRENCY, INVARIANTS, SYSCALLS]
---

## Today

- A page becomes dirty in `mark_dirty` (`aspace.rs:5689`), which returns nothing and cannot fail. Three paths reach it: `write_step` through
  `mark_written` (:8409, :8925), `pager_page(.., write)` for faults and kernel copies (:10595), and `word_written` (:7962) for a PI futex word.
- A write refused by the disk is found only at writeback, after `write()` succeeded.
- When the file system refuses a page at writeback, fsd writes the bytes back into its own VMO to make the page dirty again
  (`doofs/src/cache.rs`, `write_page`, `keep_dirty`). With a trap on that write, fsd's one thread would wait for itself.

## The change

1. `pager_create_vmo` with `FILE | TRAP_DIRTY`. Each `Leaf` (`kcore/src/pagemap.rs:168`) gains a mask `granted`.
   - A leaf exists only where a page does, so `pager_grant` **makes the leaves of its range first**, charged to the server's job, and returns the length it granted. A leaf with a granted bit is not removed when its last page goes.
2. **The rule.** A page may go clean to dirty, or come into being by growth, only if its `granted` bit is set. Going dirty spends the bit.
   The bit also goes at a cut, at the server's own decommit and at a `pager_revoke` of the range. **Kernel reclaim of a clean page leaves it** (`aspace.rs:5663`): the server is not told of a reclaim, so clearing the bit would leak its reservation. **A page stored to while in transit needs a new grant**: the old block is already on its way out.
3. **Where it is checked.** In the plan step of a write, and in `pager_page` for a store: both can already return a need. The need is a grant
   wait (STR2's index). `mark_dirty` itself stays infallible and asserts the bit.
4. **`word_written` cannot sleep** (it runs in exit and PI cleanup). `futex_lock_pi` on a shared word in a trapped VMO is refused with
   NOT_SUPPORTED at the lock, so the case never arises. Note it in SYSCALLS.md.
5. **The pager's own writes do not trap.** The VMO object carries "is a view" (STR7), passed to `write_step`, to a stream at its creation and to a region at its map. A `vmo_write` or a stream through the server's own object marks the page dirty with no grant; one through a view traps. A store through a mapping always traps, the server's own included, so a server must not store through one: say so in SYSCALLS.md.
6. **`pager_writeback_fail(pager, vmo, offset, length)`**: pages of the range in transit become dirty again, keep their reservation (the
   `granted` state is not needed until they are clean), and are reported by the next query. Waiters for a grant on those pages are ended and look again: the page is dirty, so they need none. doofs's write-back-to-itself is deleted in STR10.
7. `pager_grant` on a trapped VMO sets bits over a page range, at most `MAX_PAGER_RANGE_PAGES`, 64 pages a step with a window between steps.

## Acceptance

- **Host** (`kcore/tests/pager_vmo.rs`, `pager_writeback_concurrency.rs`): no page is ever dirty without a spent grant; a store in transit asks
  again; a failed writeback leaves the page dirty and reported; a grant ahead lets 1,000 stores through with no request; a page granted, reclaimed and stored to asks for its contents and not for a second grant; leaves with a granted bit and no page are freed by a revoke.
- **Loom:** a store racing `writeback_begin`, `done` and `fail`. Negative control: the store in transit that keeps the old grant.
- **Suite:** `a_store_to_a_clean_page_waits_for_the_servers_grant`, `a_refused_grant_faults_a_mapped_store`,
  `a_refused_grant_is_no_space_at_the_write`, `a_server_writing_its_own_file_never_waits`, `a_system_call_writing_into_a_mapped_file_waits_before_it_has_effects`.
- For the last: audit every call with an out-buffer. Each must make its buffer writable before it takes anything (OD161). List the calls checked in the PR.
- Census boot. **Fable review.**
