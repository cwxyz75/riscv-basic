---
id: OT1
kind: slice
title: "One bundle writer that a program outside the C library can use, and the dead end: a program never starts with descriptor 0, 1 or 2 empty"
area: libc
horizon: long
complexity: M
change_risk: M
epic: one-table
blocked_by: []
refs: [OT0, OD428, S4-SPEC]
---

**Acceptance, written first.**
- Suite (C): a program started with a bundle that names only descriptor 1 finds 0 and 2 open (`fcntl(F_GETFD)` succeeds on each); a read
  of 0 returns 0; a write to 2 returns its length; `fstat` of each says a character device; `isatty` is false; `poll` reports both ready;
  the program is not ended by any of it; and its first `open` returns 3.
- Suite (C): a program started with no bundle has dead ends at 0, 1 and 2.
- Suite (C): **the idiom keeps working**: `close(0); open(...)` in a running program returns 0, and so does `close(1); dup(fd)` return 1.
- Suite (C): a program that closes 1 and then `exec`s, and one that `posix_spawn`s with `addclose(1)`: the new program has a dead end at
  1, not a closed descriptor, and still nothing at 3.
- Suite (C): a dead end at 0 that the program `dup`s to 5 is not handed on: the program it starts has a dead end at 0 and nothing at 5.
- Host: the shared writer and `libc`'s reader agree on a bundle of a pipe, a terminal, a file with a stream and a working directory (a
  round trip through `fdbundle`), and a record the reader refuses loses only its handles.
- Mutation: remove the fill and the first two suite tests fail.

**The change.**
1. **The dead end** (S4-SPEC, the amendment "a program never starts with descriptor 0, 1 or 2 empty"). A kind of description in the C
   library's table that holds no handle and no kernel object and behaves as `/dev/null`. It is put at each of 0, 1 and 2 that is empty
   **in one place**: the library's start, after the bundle has been read (`libc/src/start.rs`), so at every program start, an `exec`'s
   included, and no starter does it. Only at start: `close` frees the number. It is never written into a bundle.
2. **One writer.** The part of `libc/src/bundle.rs` that makes the channel, sets its capacity, writes `fdbundle`'s messages and lets go of
   its end moves to where a program without the C library's table can call it (in `rt`, over `fdbundle::Writer`), and the C library calls
   the same code. It takes records, not a descriptor table.
3. A helper for the common case: a bundle of up to three pipe or terminal records and a working directory, from handles. OT3 and OT5 use it.

**Deletes.** The C library's private copy of the channel-writing code.

**Not here.** No role is withdrawn; the C library still takes the stream roles when no bundle came (OT6 removes that), and the dead end
fills what is empty after that.
