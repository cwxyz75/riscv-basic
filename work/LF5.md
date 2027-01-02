---
id: LF5
kind: slice
title: "Descriptors and files in libc refuse with an errno (fd, file, locks, glob, search, netdb, env, mmap)"
area: libc
horizon: long
complexity: M
change_risk: M
epic: libc-falloc
blocked_by: [LF2, LF4, DL8]
refs: [LF0]
---

Slice E of the `libc-falloc` epic (LF0; `docs/records/libc-falloc-plan.md`). Slice letters in the text: A=LF1, B=LF2, C=LF3, D=LF4, E=LF5, F=LF6, G=LF7, H=LF8.

Files: `libc/src/fd.rs`, `fdkinds.rs`, `file.rs`, `file/lock.rs`, `fd/locks.rs`, `compat.rs` (env, `opendir`, `realpath`, `msync`, `mprotect`), `glob.rs`, `search.rs`, `netdb.rs`, `stdlib.rs`, `posix2.rs`, `words.rs`, `native.rs`. About 90 sites.

- `open` stops copying the mount table on every call (`fd.rs:1064`, `1243`): the table becomes a shared snapshot swapped on mount and `chdir`.
- What libc hands to a C caller (`glob`'s vector, `getaddrinfo`'s list, `realpath`'s result) is `malloc`'s, so its free is plain `free`.
- The `os` crate, the plan's one recommendation for it: `Dir::next_entry` returns `Result<Option<DirEntry>>` before `LIBOS_1` is released.
- Acceptance: the sweep's `open`, `fopen`, `opendir`, `getcwd`, `realpath`, `glob`, `regcomp`, `getaddrinfo`, `hcreate`, `tsearch`, `setenv`, `mmap`, `flock` and `fcntl` lock scenarios.
