---
id: STR3
kind: slice
title: "Kernel: a file server makes a file VMO at the largest file size, so growth moves only the content size; a touch past the end faults; truncation works with children and mappings"
area: kernel
horizon: long
complexity: H
change_risk: H
epic: streams
blocked_by: [STR1]
refs: [STR0, STR1, OD248, OD394, INVARIANTS, SYSCALLS]
---

## Today

- `vmo_set_size` grows and shrinks a pager VMO page by page (OD248). **A shrink is refused while the VMO has a child** (`aspace.rs:9703`), so any
  `MAP_PRIVATE` mapping of a file makes `ftruncate` leave the VMO long.
- A pager VMO never reads as zeros by itself. `need_of`, `extend_need_run`, `flush_step`'s clamp and `still_needed` compare with `pages`.
- The WRITEBACK notice is sent again only after a query reaches `v.pages` (`aspace.rs:5765`), and one query covers at most 16,384 pages. On a
  256 GiB VMO that is 4,096 calls.

## The change

1. `pager_create_vmo` gains the flag `FILE`: the VMO has the largest size (`abi::user::TOP`), a `FileRec` with `content = bytes`, and a size no
   call changes. `vmo_set_size` on it is ACCESS_DENIED.
2. **End of file.** Let `last = page_round_up(content)`.
   - A fault or a kernel copy at or past `last`: a PAGER exception, or the copy's error, with **no request sent**. Replace the comparisons with
     `pages` listed above by `last`; do it through one helper, `file_end(v)`, that returns `pages` for a VMO with no `FileRec`.
   - A PRIVATE child asks its parent's rule through the parent.
   - A stream write past `last` makes the new pages zero-filled in its own section; the pager is not asked for their contents.
   - **The old tail page.** If `content` ends inside a page, growth changes that page (its tail is zeroed). It joins what the first chunk must resolve: asked for if absent, and, from STR4 on, granted if clean.
3. **Cutting.** `vmo_set_content_size` to a smaller size is allowed with children and mappings. The first section lowers `content`, so readers
   are short at once. Then pages past the new end are dropped in slices under `Holder::range`, dirty ones too, their waiters ended as
   `pager_shrunk` does now (`ksys/src/pager.rs:1978`). A PRIVATE child keeps pages it owns and faults past the new end for the rest.
   **Growth during a cut** would show old pages again, or lose new ones to a later slice. A stream write that ends past the cut while `Holder::range` is up waits for that holder by the existing fence wait before it moves `content` (`write_step` does not look at the holder today; `write_held_off`, `aspace.rs:8511`, looks at SNAPSHOT copies only).
4. **The notice.** Re-arm `told` when a query reaches `content`, not `pages`. `pager_query_dirty` also returns the content size and
   `modified_ns`, so the server learns of a growth with the pages that made it.
5. `vmo_read_async` checks its range against the content size at completion, and answers short.

## Acceptance

- **Host** (`kcore/tests/pager_vmo.rs`, `vmo_ops_model.rs`, `vmofamily_model.rs`): the reference model gains a content size; random cuts and growths
  with PRIVATE children, mappings and dirty pages; charges return exactly.
- **Host, work count:** one `query_dirty` round over a file with 10 dirty pages costs the same at 1 MiB and at 100 GiB of VMO.
- **Suite:** `a_load_past_the_end_of_a_mapped_file_faults`, `a_growing_write_asks_for_the_old_tail_page_at_most` (with the tail unaligned and reclaimed first),
  `a_file_mapped_privately_can_be_cut`, `cut_then_grow_reads_zeros`, `a_reader_waiting_for_a_page_that_is_cut_ends`.
- **Mutation checks:** send the request past `last`; skip the zero tail on a cut then growth; let a write grow between two slices of a cut.
- Census boot. **Fable review.**
