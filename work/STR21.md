---
id: STR21
kind: slice
title: "Kernel: a wait on another program is asked for. process_map refuses a File, and any memory a user pager supplies, unless the caller passes MAY_WAIT, and the VMO topic reports every kind"
area: kernel
horizon: long
complexity: M
change_risk: M
epic: streams
blocked_by: [STR18, STR20]
refs: [STR0, STR18, STR20, DSC4, DL4, OD234, OD417, OD445, S4-SPEC, KERNEL-V1-SPEC, INVARIANTS, SYSCALLS]
---

**The owner's decision** (2026-12-21, OD445). It is finding F1 and recommendation R1 of `docs/records/ipc-vmo-review-2026-12-21.md`.

**The spec text is approved** (owner, 2026-12-21, OD447). This ticket's PR appends the amendment "a wait on another program is asked for" from `docs/records/spec-drafts-2026-12-21.md` to the end of the spec, word for word, with its approval paragraph. Nothing else in a spec changes.

## Today

- A client makes a pager and a VMO of it, and sends the VMO to a server. `vmo_read` of it stops the server's thread until the client answers.
  A touch of a mapping of it does the same, and an interrupt does not end that wait (`kernel/src/user/pagers.rs`, `pager_wait_leave`).
- The server cannot ask first: the VMO topic's flags are RESIZABLE, RESERVE and LARGE (`ksys/src/info.rs:266-270`).
- What protects servers is a convention: they read a client's VMO with `vmo_read_async` only (`rt/src/aread.rs`). Nothing enforces it.

## The change

1. **The rule, in one sentence:** *`process_map` of a File, or of a VMO a pager supplies, is refused with NOT_SUPPORTED unless the caller passes MAY_WAIT.*
   - The flag is `MAY_WAIT` (64). It is needed for **every File**, copies included, whatever backs it, and for a pager's VMO. A File always needs it so that a program does not work on `/tmp` and fail on the disk, and so that a server
     that expected plain memory and was sent a File is told.
   - **`vmo_read`, `vmo_write` and `vmo_commit` need no flag.** After STR20 no VMO has a pager above it, and a File is WRONG_TYPE there. The one VMO on which they can wait is a pager's own, and
     STR22 stops that handle from being sent to anyone. **Between this ticket and STR22 a client can still send one**: servers keep to read requests, as today.
   - A mapping that was allowed stays allowed: `process_clone_region` and `process_protect` ask nothing. A fault never asks.
   - Not covered, on purpose: swap (the system's own), a stream call and a read request (their type says what they do), and the kernel's holds and walks.
   - The refusal comes after the rights and before anything is charged. It is decided once, at the call: neither the type nor `pager` ever changes.
2. **The VMO topic says what the VMO is.** The flags word gains: PAGER (a user pager supplies it), WRITER_PAYS, GRANT_LIMITED, READ_ONLY, CHILD, PHYSICAL, DMA, and MAKER (this handle's object). Bits only; each is one field read in the section the
   topic already takes. The FILE topic (STR20) gains one, PAGER.
   DSC4's seals go into the same word: leave them room, and say so in `abi::info`.
   - **No FILE or TRAP_DIRTY bit** (the owner, 2026-12-21), not even for the time between this ticket and STR22, which removes those
     variants. The topic reports what the approved text's item 4 asks (`docs/records/spec-drafts-2026-12-21.md`, "a wait on another program is
     asked for") for the kinds that exist after STR20, through the bits listed here. The draft is not edited.
3. **Callers.** libc's `mmap` and `rt`'s mapping of a file pass the flag for a File. `rt::direct` and fsd map no pager memory (they
   read and write by handle), so they pass nothing. **No server passes it to map, into its own address space, a handle a client sent.** (The launcher will map a client's program into the *new process*, DL4, and never touches
   that mapping: that is allowed.) The PR lists
   every place that passes it, with the reason.
   - `scripts/check_docs.py` (or a check beside it) keeps that list: a new use of MAY_WAIT in `daemons/` that is not on it fails the docs check.

**ABI:** a major of its own (a `process_map` that worked is now refused without the flag: a changed meaning). **INVARIANTS:** V1's pager exemption (OD234) now reads "with MAY_WAIT"; a new row states the rule of item 1.
**SYSCALLS:** `process_map`, the topics.

## The antipatterns

One test in `process_map`, in a section it already takes. No lock, wait, walk or allocation.

## Acceptance

- **Suite:** `a_server_that_maps_a_clients_pager_memory_is_told_not_stopped`: a client whose pager never answers; `process_map` answers NOT_SUPPORTED at once
  for the pager's VMO, a File over it, a copy of the File and a copy of the copy. With the flag each works once the pager supplies. `a_file_is_mapped_only_with_may_wait`, on `/tmp` and on the disk. `a_swapped_page_needs_no_flag`.
  `the_vmo_topic_names_every_kind`, a table over every way to make a VMO.
- **Host:** a model over random families of VMOs, Files and copies: an object whose chain reaches a user pager is always a File or that pager's own VMO, and mapping it without the flag is always
  refused. **Mutation check:** let `vmo_create_child` take a pager's VMO: the model finds a VMO that waits.
- The C library's `mmap` tests and `fork.c` pass unchanged. One narrowed one-hart boot. **Fable review.**
