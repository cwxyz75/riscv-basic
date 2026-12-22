---
id: STR19
kind: slice
title: "memfsd's boot-image files: the read lender is a File over a read-only child of the image at the file's exact length, so the copies go; procd makes its snapshot at its length"
area: fs
horizon: long
complexity: L
change_risk: L
epic: streams
blocked_by: [STR15, STR17, STR18]
refs: [STR0, STR9, STR12, STR17, STR18, OD212, OD213, S4-SPEC]
---

**Why.** STR9 copies each boot-image file a stream is asked for into a fresh VMO in memfsd's job, because the image's children could not
have a content size (PR #1355, deviation 5). After STR18 every VMO has one from its creation, and a child's is the length asked for. The
evaluation is `docs/records/vmo-content-size-uniform-2026-12-21.md`, section 7.

File and line references are to a7f7312d on `epic/streams`.

## Today

- `Tree::image_copy` (`daemons/src/bin/memfsd.rs:758-795`) makes a VMO at the file's page-rounded length, copies the file in through a
  4 KiB buffer, sets its content size and keeps it in `image_copies` for memfsd's life. It costs memfsd's job up to the whole image in
  pages.
- `file_vmo` (`memfsd.rs:974`) already makes a read-only PRIVATE child of the image per file for `GETVMO`, at the page-rounded length,
  charged no pages (OD213 (9)). An empty file is one page of its own (`vmo_create(1)`).
- procd's `make_snapshot` (`daemons/src/bin/procd.rs:599-620`) makes a VMO larger than the text, writes it, and then sets the content
  size.

## The change

1. **memfsd.** `file_vmo` makes the child at the file's **exact** length (`len`, not rounded), which STR18 allows; its content size is
   then `len`.
   - The empty file stays a page of its own, with content size 0, set on memfsd's own handle before it is narrowed.
   - **The image file's read lender (STR17, item 6) is a READ File over that child** (STR20), in place of one over the copy. The client makes its
     stream from a duplicate of it, as STR17 says. STR17 keeps the copy and leaves its removal to this ticket: this is that ticket.
   - Delete `image_copy` and `image_copies`.
   - `GETVMO` and the stream share the one child per file. `file_vmos` is the only map.
2. **What a client can see** is unchanged. The child maps and `vmo_read`s its last page whole. That page's bytes past the file are the
   image's zero padding (`proto::bootimg` starts every file on a page and zeros the rest of its last page; `init`, `sessiond` and
   `authd` check it). Say so beside `file_vmo`.
3. **procd.** `make_snapshot` makes the VMO at `text.len()` when it is not 0, and drops its `vmo_set_content_size`. An empty rendering
   keeps one page and sets 0. procd claims its snapshot with `vmo_create_maker` (STR15 moves that call) and binds NO_HOLDERS on the
   maker, as today it binds it on the handle that set the size (`procd.rs:573-577`).
4. The memfs fake (`memfs/tests/common/mod.rs`) needs nothing more than STR18 gives it.
5. **Left for this ticket by STR18 (its review, item 8).** Until this ticket, `file_vmo` (`daemons/src/bin/memfsd.rs`) rounds the child it makes of an image file
   up to whole pages, so its content size is the pages' bytes, not the file's length: a client that makes a stream from the handle `GETVMO` gives it **reads the image's zero
   padding past the file's length** as file content (a mapping and `vmo_read` show it already). STR18 leaves it on purpose: the exact length is this ticket's, with the copies' removal.
   The acceptance below checks that a stream over the child ends at the file's length.

No kernel, ABI or lock change. No spec change: S4-SPEC's 2026-12-20 amendment, item 1 ("A file of the boot image has a stream with READ
only"), is replaced by the STR17 amendment approved on 2026-12-21 (`docs/records/spec-drafts-2026-12-21.md`, item 1: "A file of the boot image
has a File with READ only"), which STR17's PR appends. This ticket keeps to that text.

## The antipatterns

Nothing walks, nothing allocates under a lock, and nothing waits. The copy, a loop over the file's bytes in memfsd's one thread, goes.

## Acceptance

- **Suite:** `a_boot_image_file_is_streamed_without_a_copy`.
  - It opens three image files, reads each to its end through the stream, and compares the bytes with `GETVMO`'s child.
  - It also makes a stream from the handle `GETVMO` gives for an image file whose length is not a whole number of pages and checks that it ends at the length (item 5).
  - It reads memfsd's job's page usage before and after: it must not grow by the files' pages. This is the oracle for "no copy".
  - It must fail on today's code.
- **Suite:** the STR9 image tests and `cat` of a 1 MiB image file pass, and STR9's count still holds (no READ message).
- **Suite:** STR12's `/proc` tests pass unchanged (`ps`, `free`, `nproc` in the shell test).
- `memfs` and `fileserver` host tests pass. Default review.

## Built (the pull request)

- The ticket's text names `file_vmo` and `file_vmos`; STR17 had already replaced them. The read lender of an image file is `image_lender` (`image_lenders` is its one map, shared by the
  stream and `GETVMO`): a READ File over a private child of the image at the file's exact length, the empty file a page of its own with content size 0. `image_copy` and `image_copies` are gone.
- procd's `make_snapshot` makes the VMO at the text's length (a page, cut to 0, for an empty rendering) and sets no size; it already claimed with `vmo_create_maker` (STR15).
- The acceptance test is `a_boot_image_file_is_streamed_without_a_copy` (in `init/ktests.txt`).
