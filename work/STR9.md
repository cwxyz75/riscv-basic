---
id: STR9
kind: slice
title: "memfsd hands out streams for /tmp and the boot image, OPEN replies with one, and rt and libc read and write through it"
area: fs
horizon: long
complexity: H
change_risk: M
epic: streams
blocked_by: [STR2, STR7, STR8]
refs: [STR0, STR1, STR2, STR7, FA5, FA6, OD410, S4-SPEC]
---

## Today

- OPEN's reply carries no handle (`proto/src/file.rs`). Every read and write of a memfsd file is a message of at most 32 KiB; `DATA_VMO` is
  NOT_SUPPORTED (`memfsd.rs:664`). Yet each `/tmp` file is its own VMO, and each image file a read-only child of the image's.
- Rust programs (`cat`, `sh`, `basic`, `init`, `httpd`) read and write by message whatever the server.

## The change

1. **Wire.** OPEN's reply may carry one handle: a stream with the rights the open asked for. A server with no stored data (devd) sends none
   and serves READ and WRITE as before. Bump the protocol version; all programs are in one image.
2. **memfsd.** `open_data` makes the stream from a view (STR7). Image files: READ only.
   `/tmp` files: attach grants (STR2) when the file is made.
3. **Granting.** On a GRANT request run today's checks in their order (largest file, half of RAM, the account, the commit) for
   `max(asked, step)`, where `step` doubles from 16 KiB to 1 MiB with the file. If only `asked` fits, grant that; if not even that, grant what
   fits or fail with the status the old WRITE gave, so `EDQUOT` and `ENOSPC` stay exact to 16 KiB.
4. **Unused grant** goes back with `pager_revoke` when the last stream closes, and when another file of the same account is refused: keep an
   intrusive list per account of files with spare grant, and take from its head until the request fits.
5. **`rt::fs::File`** holds `{ channel, stream }`. `read`, `read_all`, `write`, `write_all`, `append` use the stream when there is one. The shell's
   `>>` opens with APPEND in place of GETSIZE then WRITE (`sh.rs:3126`), which was not atomic.
6. **libc.** `File` uses the stream for `read`, `write`, `readv`, `writev`, `pread`, `pwrite`, `lseek` and the size in `fstat`. `F_SETFL` sets APPEND on the
   stream and `F_GETFL` answers truly (today 0, `fd.rs:1989`). Files with no stream keep the old path until STR11.
7. **Times.** memfsd takes size and mtime from the VMO topic at STAT, FSTAT and READDIR of an open file, and keeps them in the node at let-go. (Queries by size and time are fsd's: STR10.)
8. **Standard streams to a started program** pass the stream handle beside the connection, in this ticket and not later: a child that appends by message while its parent appends by stream would not take the append hold, and one could overwrite the other. That changes the fixed three handles of `proto::spawn` and the shell's count (`sh.rs:1369`): a flag bit per stream says a second handle follows. DSC2 replaces it.
9. **A server that sends no stream** (devd for good, procd until STR12) is served by the message path in `rt::fs` and libc, which stays.

## Acceptance

- **Host:** `memfs/tests/owners.rs`, `paged.rs`, `iol7.rs`: an account's grants and usage never exceed its limit over random files and revokes; a refused file is served after a neighbour's spare grant is taken.
- **Suite:** `a_write_to_tmp_is_one_system_call_at_any_offset`, `a_tmp_file_stops_at_its_accounts_bytes` (the old `ctest_hits_edquot_at_its_accounts_file_bytes`, same figures to 16 KiB),
  `fork_shares_file_offsets` unchanged, `two_shells_append_to_one_log`.
- **C, against the host** (`libc/tests/c/files.c`): `O_APPEND` switched by `fcntl`, `lseek(SEEK_END)`, gaps, `writev`.
- **Count:** `cat` of a 1 MiB image file sends no READ message. Default review.
