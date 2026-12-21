---
id: STR22
kind: slice
title: "Kernel: a pager's VMO is a file. The pager VMO without FILE, the RESIZABLE one, and FILE without the dirty trap go, since nothing uses them after fsd moves"
area: kernel
horizon: long
complexity: M
change_risk: M
epic: streams
blocked_by: [STR10, STR11, STR19, STR21, STR23, STR24]
refs: [STR0, STR3, STR4, STR5, STR10, STR21, OD248, OD445, KERNEL-V1-SPEC, INVARIANTS, SYSCALLS]
---

**The owner's decision** (2026-12-21, OD445). It is recommendation R2 of `docs/records/ipc-vmo-review-2026-12-21.md`, as sections 4 and 7.1 state it.

**The spec text is approved** (owner, 2026-12-21, OD447). This ticket's PR appends the amendment "a pager's VMO is a file" from `docs/records/spec-drafts-2026-12-21.md` to the end of the spec, word for word, with its approval paragraph. Nothing else in a spec changes.

## Why

After STR10 and STR11 the only pager VMO a program makes is FILE with TRAP_DIRTY and WRITER_PAYS. The others stay in the kernel, the tests and SYSCALLS, and
each multiplies the answers a call can give.

## The change

1. `pager_create_vmo` always makes a file VMO: the largest size, a content size of `bytes`, and the dirty trap. Its only flag is WRITER_PAYS. The bits FILE,
   TRAP_DIRTY and RESIZABLE are INVALID_ARGS there.
2. Go: a pager VMO's `vmo_set_size` and its exemption in the strangers' check for a resize (OD248), `pager_query_dirty`'s buffer without a header, the
   branches `is_file_pager` and `trapped` separate from "has a pager", and STR20's case for a File over a pager's VMO made without FILE.
3. **The handle `pager_create_vmo` returns has no TRANSFER**, nor has any duplicate, so it cannot be sent in a message. With STR20 this makes one sentence true of the whole system: ***no `vmo_` call on
   a VMO somebody sent you, and no touch of a mapping of it, waits for another program to act.*** A File, a stream and a read request may; a stream even over a plain VMO, since a write that
   grows it queues for the append hold, which another writer keeps while it waits for a grant. It waits for STR11 because `rt::direct` is given fsd's VMO until then. (`process_clone_handles` copies it into a process of the same job that its
   holder made, as every handle with DUPLICATE. The STR15 tests that send a FILE maker to another process change: the maker of an ordinary VMO can still be sent.)
4. **WRITER_PAYS stays a flag.** It is a policy, and a server of read-only files has no use for it.
5. **What this costs, and the review understated it.** A pager that does not care about dirtying cannot grant a whole file in one call: a grant covers at most
   `MAX_PAGER_RANGE_PAGES` (64 MiB), pays for index leaves, and is spent when the page goes dirty. It answers GRANT requests like fsd. A pager whose
   files are only read never meets one.
6. **Tests that use a plain pager VMO** (`ksys/tests/pager_calls.rs`, `reclaim_calls.rs`, `aread_rig.rs`, `kcore/tests/pager_vmo.rs`, `cow_rmap_model.rs`,
   `reclaim_model.rs`, the suite and others) move to file VMOs and answer grants. A test whose subject is a removed variant goes, and the PR names it.

**Stop and ask** if STR10 has shown a need for one of these variants, or if a later epic's ticket names one.

**ABI:** a major of its own: `pager_create_vmo` is on `main` without FILE.

## Acceptance

- **Suite:** `a_pagers_vmo_cannot_be_sent`: ACCESS_DENIED from `channel_write` and `channel_call`, for the handle and for a duplicate; `handle_duplicate` cannot add the right.
- `pager_create_vmo` with each removed bit is INVALID_ARGS. A grep in the docs check refuses the removed names outside `docs/records/`.
- The pager, reclaim, cut, grant and payer models pass with every pager VMO a file. No test of a behaviour that stays is lost: the PR maps each old test to its new form.
- The PR states the lines deleted and the branch sites removed. One narrowed one-hart boot. **Fable review.**
