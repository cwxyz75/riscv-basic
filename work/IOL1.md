---
id: IOL1
kind: slice
title: "Paths are Linux's: PATH_MAX 4096 at the C library, no component count, link targets of 4095 bytes, ENAMETOOLONG, pathconf"
area: fs
horizon: long
complexity: M
change_risk: M
epic: io-limits
blocked_by: []
refs: [IOL0, OD406, OD410, S4-SPEC, FS-SPEC, USER-VIEW-SPEC, T334, FI7]
---

## Today

- `proto/src/file.rs:15` `MAX_COMPONENTS` 32 and `:16` `MAX_PATH` 1024, enforced only in `split_path` (`:492-508`: `TooLong` past 1024
  bytes, `TooDeep` past 32 components). Callers: `init/src/bin/fsd.rs:1456,1491,1765,1785,1867,1899,2081`,
  `init/src/bin/memfsd.rs:539,567,667,862,894,968`, `init/src/bin/devd.rs:218`, `init/src/bin/procd.rs:534`.
- `path_status` (`proto/src/file.rs:449-454`) maps `TooLong` (a component over 255 or a path over 1024) and `TooDeep` to `BAD_REQUEST`;
  only `fsd.rs:453` and `memfsd.rs:186` give `NAME_TOO_LONG` (a doofs or memfs `BadName` over 255). So `open()` of a 1025-byte or a
  33-component path is not `ENAMETOOLONG`.
- `proto/src/file.rs:457` `MAX_LINK_TARGET` 1024, checked in `check_link_target` (`:463-486`), called by `memfs/src/lib.rs:1362`,
  `doofs/src/lib.rs:629`, `fsd.rs:1476`. `memfs/src/lib.rs:71` has its own unused `MAX_LINK_TARGET` 1024.
- The C library already says `PATH_MAX 4096` (`libc/include/limits.h:4`) and `MAXPATHLEN 4096` (`libc/include/sys/param.h:6`) and
  refuses nothing itself: a path goes through `path_bytes` (`libc/src/fd.rs:1028`, 15 callers in `fd.rs`) to `pathres::open_following`
  (`pathres/src/lib.rs:174`) and the server says no. `FILENAME_MAX` is 1024 (`libc/include/stdio.h:10`; glibc's is 4096). There is no
  `pathconf` or `fpathconf` (T334: `sem_unlink/5-1` is skipped for it, `libc/tests/c/pts.pshared.skipped:8`).
- `pathres::open_following` joins `place.rel` after each link (`:190`) with no length check.
- Pinned by `proto/tests/wire.rs:412-418` (255/256 names, 32/33 components, a 129 x 9-byte path) and `:988-992` (1024- and 1041-byte
  targets refused); the suite's `memfsd_paths_cannot_escape_a_directory_handle` (`init/src/bin/suite.rs:27976-28000`: 33 components
  `BAD_REQUEST`, a 256-byte name `BAD_REQUEST` or `NAME_TOO_LONG`); S4-SPEC 7 (l.166-167) and FS-SPEC 9.1 (l.203), amended by OD410.

## Solution

1. **`proto::file`.** Delete `MAX_COMPONENTS`, `MAX_PATH` and `PathError::TooDeep`. `split_path` keeps the per-component rule (`valid_name`)
   and refuses the empty path; it has no length or count check of its own. The request decoder already bounds the payload by `MAX_IO`,
   which is the only bound on a path on the wire (one request then walks at most `MAX_IO / 2` components: a bound on one call's work).
   Add `pub const PATH_MAX: usize = 4096` (Linux's, NUL included) and set `MAX_LINK_TARGET = PATH_MAX - 1` (4095, Linux's `symlink(2)`
   limit). `path_status`: `TooLong` is `NAME_TOO_LONG`, `BadEncoding` stays `BAD_NAME`, the rest `BAD_REQUEST`. Delete
   `memfs/src/lib.rs:71`. Update `check_link_target`'s doc comment (1 to 4095 bytes).
2. **`rt::fs`.** A request whose path, or path pair (rename, symlink), does not fit `MAX_IO` is not sent: the call answers
   `NAME_TOO_LONG` (as `Stopped::Status(NAME_TOO_LONG)` for the walking calls), so an over-long expansion reaches the caller as
   `ENAMETOOLONG`.
3. **`pathres`.** Add `pub const PATH_MAX: usize = 4096` (the crate has no dependencies; a `libc` host test asserts it equals
   `proto::file::PATH_MAX`) and `Fail::TooLong`. `open_following` refuses `path.len() >= PATH_MAX` before placing it. Linux bounds the
   input path only; an expansion by links is bounded by the wire (step 2), 32 KiB, which needs at least eight chained targets of the
   largest length (S4-SPEC 7 as amended).
4. **`libc`.** `path_bytes` becomes `path_arg(p) -> Result<&[u8], c_int>`, refusing `strlen >= PATH_MAX` with `ENAMETOOLONG` (36); every
   caller in `fd.rs` returns -1 with `errno` from it. `status_of` maps `Fail::TooLong` to `ENAMETOOLONG` (as `fd.rs:666` maps
   `NAME_TOO_LONG`). `FILENAME_MAX` 4096. `pathconf(path, name)` and `fpathconf(fd, name)` in `libc/src/fd.rs` (`pathconf` resolves the
   path as `stat` does and fails as `stat` would; `fpathconf` fails `EBADF` for a closed descriptor): `_PC_PATH_MAX` 4096, `_PC_NAME_MAX`
   255, `_PC_PIPE_BUF` 4096, `_PC_SYMLINK_MAX` -1 with `errno` unchanged (no figure of its own, glibc's answer), any other name -1 with
   `EINVAL`. The `_PC_*` numbers are glibc's, in `libc/include/unistd.h`: `_PC_LINK_MAX` 0, `_PC_MAX_CANON` 1, `_PC_MAX_INPUT` 2,
   `_PC_NAME_MAX` 3, `_PC_PATH_MAX` 4, `_PC_PIPE_BUF` 5, `_PC_SYMLINK_MAX` 19, with the prototypes.
5. **T334's `sem_unlink/5-1`.** Delete its line from `libc/tests/c/pts.pshared.skipped` and add its verdict to `pts.pshared.expected`
   from a Linux run (`scripts/posix_tests.py --pshared-write`; the CI job that builds the transcript on Linux prints it if the engineer
   has no Linux host). Then strike T334's `sem_unlink/5-1` bullet with a dated note and remove `IOL1` from its `fixed_by`.
6. No ABI and no wire layout change: the `NAME_TOO_LONG` status exists.

## Acceptance check (written first)

- **`libc/tests/c/paths.c`** (`ctest paths [dir]`), transcript `libc/tests/c/paths.expected` produced on a Linux host
  (`scripts/posix_tests.py --paths-c`, held to it by `--wait-self-test` as `fdkinds` is). In `dir` (default `/tmp`): make 100 nested
  directories of 39-byte names (a 4000-byte path of 100 components) and create, write, `stat`, read back and unlink a file at the bottom
  by its full path; a 4095-byte path names `ENOENT` and a 4096-byte one `ENAMETOOLONG`; a 255-byte name works and 256 is
  `ENAMETOOLONG`; `symlink` with a 4095-byte relative target (`x/x/.../x`) succeeds and `readlink` returns all 4095 bytes, a 4096-byte
  target is `ENAMETOOLONG`; two chained links whose expansion is about 6000 bytes open a file at the bottom of the tree;
  `pathconf(dir, _PC_PATH_MAX)` 4096 and `_PC_NAME_MAX` 255. On the OS only, printing nothing (as `epoll.c` does for its OS-only part): an
  expansion past 32 KiB is `ENAMETOOLONG`. `scripts/s4e_shell_test.py` runs `ctest paths` (memfsd's `/tmp`) and `ctest paths /mnt/store`
  (doofs, as `ctest mmap disk`). Fails today: the 33rd `mkdir` is refused, and so are the 1025-byte path and the 1025-byte target.
- **Host** (run once by the engineer): `proto/tests/wire.rs`: `split_path` accepts 2000 components and 32,000 bytes; a 256-byte component
  is `TooLong` and `path_status(TooLong)` is `NAME_TOO_LONG`; `check_link_target` accepts 4095 bytes and refuses 4096.
  `pathres/tests/resolve.rs`: a 4096-byte path is `Fail::TooLong` and a 4095-byte one is placed. Each fails today on its first assertion.

## Tests and docs in the same PR

`proto/tests/wire.rs:412-418,988-992`; the suite's `memfsd_paths_cannot_escape_a_directory_handle` (replace the 33-component case by
"a 256-byte name is `NAME_TOO_LONG`", keep the escapes); `docs/reference/FILE-STATUS.md` row -105 ("a component longer than
`MAX_COMPONENT`, or a path that does not fit a request"); `docs/reference/TEST-TOOLS.md` a row for `ctest paths`; INVARIANTS.md FI7 is
unchanged (the same rule, a longer bound).

## Review and gates

Default review. No kernel locking: no lock census. 400-650 lines (the C program about 200).
