---
id: STR11
kind: slice
title: "The old file paths go: rt::direct and the state page, APPEND and DATA_VMO, past-the-end writes by message, and libc shared-offset slots"
area: libc
horizon: long
complexity: M
change_risk: M
epic: streams
blocked_by: [STR10, STR12]
refs: [STR0, OD383, OD408, T51, S4-SPEC]
---

## Today

After STR10 nothing on the normal path uses: `rt/src/direct.rs` and `FileState` (`proto/src/file.rs:182-207`); `APPEND`, `DATA_VMO`; READ and WRITE
for stored files (devices keep them); in libc `append_at_end` (`fd.rs:1669`), `transfer` and `DATA_BUDGET` for data (:1085-1135), the shared-offset slots with their robust
mutex, `claim_slot`, `drop_hold`, `fork_prepare`, `release_all` (:686-1034).

## The change

1. Delete each, in this order: libc's slots (a forked child's cloned stream handle shares the offset), `rt::direct`, the servers' state pages, the two operations.
2. READ and WRITE stay in the protocol for servers with no stored data only (devd). `fileserver` answers them NOT_SUPPORTED for a file with a stream.
3. `share_the_count` and the test hooks `__os_desc_claim` and `__os_desc_release` go with the slots. Move `limits.c`'s check to a count of open descriptions.
4. `transfer` and its budget stay for READDIR and for devices. **Keep the message READ and WRITE path** for a connection that came with no stream.
5. `mmap` keeps GETVMO, which answers a File (STR20); its length is the content size. With `rt::direct` gone, no client holds a server's VMO: libc, the shell, the
   launcher and `rt::spawn` stop accepting one from a file server.
6. Strike the parts of T51 this settles.

## Acceptance

- A grep in `scripts/check_docs.py`'s style refuses `FileState`, `op::APPEND`, `op::DATA_VMO` and `rt::direct` anywhere.
- **Suite:** `a_spawned_childs_output_continues_the_parents_offset`, `a_process_killed_while_writing_leaks_no_shared_offset`.
- **C:** `/dev/null`, `/dev/zero`, `/dev/urandom` and `/proc` read and write as before.
- `fork.c`, `files.c`, `fdthreads.c`, `limits.c` match the host. The PR states lines deleted. Default review.
