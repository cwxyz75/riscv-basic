---
id: STR0
kind: slice
title: "The streams epic (umbrella): a file is read, written and appended through one kernel object, so every write fails the same way; the writer pays for what it dirties; file locks are real"
area: fs
horizon: long
complexity: H
change_risk: H
epic: streams
blocked_by: []
refs: [OD394, OD395, OD396, OD426, OD445, T114, T142, T147, FA6, FA7, DL4, S4-SPEC, FS-SPEC, KERNEL-V1-SPEC, CONCURRENCY]
---

**Purpose.** Today a write inside a file's size is a system call on its VMO, and a write past the end, an append or a truncate is a
message to the server. They fail in different ways. This epic puts every read, write and append on a kernel **stream** (OD394, modelled on
Fuchsia's `zx_stream`). The proposal is `docs/records/ipc-libc-rationalization-2026-12-14.md`, section "Files"; where research since then
corrected it, this epic's text wins.

**What research corrected (2026-12-20):**
- doofs never overwrites a block in place (`doofs/src/lib.rs:1074-1089`), so **every** page that goes from clean to dirty needs a new
  block reserved, not only holes and growth.
- A pure kernel `ftruncate` could bring old data back when the file grows again. **Truncate stays a request to the server**, which sets the size.
- `O_APPEND` can change after open (`fcntl`), so append is a flag of the stream that can be set, not a mode fixed at creation.
- `/tmp` files stay ordinary VMOs with a limit the server raises. Pager-backed `/tmp` pages would never become clean.
- A server must never wait on its own trap, and an append's hold must never block the server's own calls.

## The design in one page

| Piece | Rule |
|---|---|
| Content size | A byte-exact length per file VMO, kept by the kernel beside the page size. Reads past it are short. |
| File | What a client holds of a file: an object of its own, not a VMO (STR20). The server keeps the VMO. |
| Stream | A reference to a File or a VMO, a seek offset, read/write rights and an append flag. Duplicated and forked handles share it. |
| Append hold | One writer at a time per VMO advances the end. Waiters queue in order and lend priority to the holder. The server's calls ignore it. It is never held across a wait for the server (STR26). |
| Grant | The server allows growth (ordinary VMO) or dirtying (pager VMO) a range at a time. A write with no grant asks, and sleeps, holding nothing (STR26), until the server grants or fails it. |
| Payer | Clean pages: the server's job. A dirty page: the job that dirtied it first (OD394). |
| Let-go | The kernel tells the server when nothing outside it holds the file any more (OD396). |

## Rules for every ticket

File and line references are to commit 1c1cfc87 (2026-12-20); find the named function if a line has moved.

- **Waits.** Every wait names the event that ends it. No sleep, poll, back-off, retry loop or timeout as the end of a wait
  (CONCURRENCY rules 1 to 4). No system call answers RETRY or a status that means "call again". A deadline exists only where the program
  gave one or the outside world is being waited for. A shortage is a plain failure (OD451): a kernel call never sleeps for room.
- **Performance antipatterns** (the owner's list, as in NR0; reviewers check each):
  - no scan of a whole class of objects, and no unbounded list walked on a per-call path;
  - no global atomic written, and no single-instance lock taken, on a per-call or per-event path;
  - no work, allocation or copy under a lock that grows with a size the caller chose: slice it, with a preemption point between slices;
  - no wake-all: wake only those who can now proceed;
  - no recursion over a structure a user shapes.
- **The client pays.** Memory made on a caller's behalf is charged to the caller's job.
- **Tests.** Write the acceptance test first and watch it fail. Logic goes on the host, syscall behaviour in the suite, and only what the
  machine alone shows in QEMU. Run no smoke, no soak and no full gate: CI does. A change that touches kernel locking runs the one
  lock-census boot `TESTING.md` rule 4 asks for.
- **Reviews.** Kernel and security tickets get a Fable review and their own PR; the rest get the default review.
- **Specs.** Only the amendments this umbrella lists, and only once the owner has approved this epic's plan (OD387). `SYSCALLS.md`,
  `INVARIANTS.md` and the ABI version change in the same PR as the code.

## Tickets

| Ticket | What | Blocked by |
|---|---|---|
| STR1 | Kernel: content size and the stream object on ordinary VMOs, with ordered appends | — |
| STR2 | Kernel: grants. A write past what the server has allowed asks it and sleeps until it answers | STR1 |
| STR3 | Kernel: a file's pager VMO at its largest size; the end-of-file rules; truncation with children | STR1 |
| STR4 | Kernel: the dirty trap on pager VMOs, and "writeback failed, keep the page dirty" | STR2, STR3, STR7 |
| STR5 | Kernel: the writer pays. `Jobs::transfer`, a payer per dirty page | STR4 |
| STR6 | Kernel: a writer at its limit waits for its own pages to be written back | STR5 |
| STR7 | Kernel: the no-outside-holders signal, and the count of executable views | STR1 |
| STR8 | fsd and memfsd share one request handler (`fileserver`) | — |
| STR9 | memfsd, `rt` and libc on streams for `/tmp` and the boot image | STR2, STR7, STR8 |
| STR10 | fsd on streams: block reservations, the dirty budget, let-go, the priority ceiling | STR4-STR9, STR15, STR16, STR17, STR18, STR20, STR25, STR26, T389 |
| STR11 | The old paths go: `rt::direct`, the state page, `APPEND`, `DATA_VMO`, the shared-offset slots | STR10, STR12 |
| STR12 | procd renders each `/proc` file once, at open | STR9 |
| STR13 | Real `fcntl` and `flock` locks | STR9 |
| STR14 | Kernel: a hold is a node of the donation graph, so a queued waiter's change of priority reaches its holder (D23 rule B, OD444) | — |
| STR15 | Kernel: the file maker is claimed explicitly (a FILE VMO's handle from creation, `vmo_create_maker` for an ordinary VMO and for adoption); `vmo_set_content_size` claims nothing | — |
| STR16 | Kernel: a file's gap pages are the kernel's zeros. A watermark per file and a mark per page the pager holds above it; no request for a hole, no stale bytes after a cut | STR6 |
| STR17 | The client makes its own stream: `OPEN`, `CLONE` and `GETVMO` answer a duplicate of a File the server keeps per file (memfsd, procd), and the per-holder charge to the file's account goes | STR9, STR12, STR15, STR20 |
| STR18 | Kernel: every VMO has a content size from its creation (a child's is the exact length asked for); the file record is made when first needed; streams on any VMO `vmo_read` reads (`docs/records/vmo-content-size-uniform-2026-12-21.md`) | STR14, STR15, STR16, T390 |
| STR19 | memfsd's boot-image files: the read lender is a File over an exact-length read-only child, and the copies go; procd makes its snapshot at its length | STR15, STR17, STR18 |
| STR20 | Kernel: a File is an object of its own. What a client holds of a server's VMO is mapped, streamed, copied privately and read by request; a private copy of a File is a File; `vmo_` calls on either are WRONG_TYPE | STR7, STR15, STR16, STR18, T390 |
| STR21 | Kernel: a wait on another program is asked for (`MAY_WAIT`), and the VMO topic reports every kind | STR18, STR20 |
| STR22 | Kernel: a pager's VMO is a file and its handle cannot be sent; the variants nothing uses go | STR10, STR11, STR19, STR21, STR23, STR24 |
| STR23 | Kernel: `fork` works with a private mapping of a disk file (a SNAPSHOT of a private copy with a pager above it) | STR16, STR20, T390 |
| STR24 | Kernel: a file can always be cut, on `/tmp` as on the disk, and a touch past the end is one fault on both | STR10, STR17, STR18, STR20, STR21, STR23 |
| STR25 | Kernel: a write at its job's limit answers QUOTA at once and says if unwritten pages hold the room; STR6's wait goes | STR5, STR16 |
| STR26 | Kernel: a transfer holds nothing while it waits for a server, and a write gets leave for the whole of itself first | STR14, STR16, STR18, STR20, STR25 |
| T390 | A file's holder count leaks when a private copy is snapshotted (reproduce first) | — |
| T389 | `pager_supply` from a source page out on swap is BAD_STATE (reproduce first) | — |
| T388 | Intermittent: the quota session's bomb phase returns -1002 with no thread phase (tidy, epic streams; reproduce first, then fix) | — |

**Order** (the owner, 2026-12-21; the `blocked_by` fields above encode it). STR1 to STR9, STR12 and STR13 are done or merged. The rest lands in this order:

- **Landing order.** At most two engineers at a time ("start now" means at the engineer's convenience, not all at once).
  1. STR14 (PR #1377): fix its conflict with the epic and merge it first.
  2. STR15, STR16, T389 and T390 (STR16's STR6 has merged). They merge in the order **T389, STR15, T390, STR16**, and each merges the epic
     into its branch before its PR is opened, since they share kernel files (`kcore/src/aspace.rs`, `kcore/src/aspace/file.rs`).
  3. STR18 and STR20, in that order, then STR26. STR25 lands when its spec text is approved and an engineer is free: it only takes code out, and whoever lands second merges (STR18 was under way when it was filed).
  4. STR17, STR21 and STR23 in parallel (STR23 also needs T390).
  5. STR19 and STR10 (each after STR17; STR10 also needs STR16, STR25, STR26 and T389).
  6. STR24 (after STR10, STR21 and STR23), then STR11, then STR22.
  - T388 (a tidy with no blocker) starts whenever an engineer slot is free.
- **`work.py ready`** hides a ticket whose blockers have merged but are not closed yet (they close at the epic's smoke): check the merged PRs as well.

**ABI sequence on the epic.** 27.8 STR6 (merged); 27.10 T389 (merged first); 27.11 STR14 (a new `debug_stat` selector, minor; 27.9 was never used). Then each ticket takes its bump when it
merges, in landing order: a ticket that changes or removes a meaning takes the next major (N.0, so of STR15 and STR16 the first to merge is
28.0 and the second N+1.0); a relaxation (a refusal that now succeeds, an argument accepted that was refused) is a minor bump of the major in
force (the owner, 2026-12-21: T389, STR23); a ticket with no kernel change takes none (T390 if its fix changes no answer, STR17, STR19).
(STR25 and STR26 are majors too, added on 2026-12-21: the numbers after STR16's 29.0 move up in the order things land.) Before they were added, that was T389 27.10, STR15 28.0, STR16 29.0, STR18 30.0, STR20 31.0; STR21's major and STR23's minor follow in
whichever order they merge, then STR24 and STR22 a major each.

**Place in the sequence** (`docs/records/epic-sequence-2026-12-20.md`): after `falloc-core`, before `descriptors`. New code uses `falloc`'s
types from the start. FA6 and FA7 convert what this epic leaves.

**Spec amendments: approved and made** (owner, 2026-12-20, OD437): KERNEL-V1-SPEC, S4-SPEC and FS-SPEC each end with one dated 2026-12-20. Build what they say. If a ticket and an amendment differ, stop on that part and say so: the permission covers those three texts and no further change.

**More amendments are approved, and not yet in the specs** (owner, 2026-12-21, OD447): `docs/records/spec-drafts-2026-12-21.md`, for STR17, STR20, STR21, STR22 and STR23. Each ticket's PR appends its own, word for word. STR24's is in `spec-drafts-2026-12-21-cuts.md` (OD450). The permission covers that text and no other change.

**Done when** `write()` makes one system call whatever the offset, on `/tmp` and on the disk; no file operation but open, stat, truncate,
sync, locks and directory work sends a message; and D7's charge rule holds under the models.
