---
id: DSC2
kind: slice
title: "A started program inherits every descriptor not marked close-on-exec: one bundle channel carries a record and the handles of each open description, and posix_spawn file actions work on any descriptor"
area: libc
horizon: long
complexity: H
change_risk: M
epic: descriptors
blocked_by: [DSC1]
refs: [DSC0, OD118, OD389, OD408, T136, DL1, S4-SPEC]
---

## Today

- The path is libc `start` (`libc/src/spawn.rs:438`), a `proto::spawn` request, the shell's `serve_spawn` (`init/src/bin/sh.rs:1130`), the launcher, `rt::startup::read`, libc's `run_main`.
- Exactly three stream handles pass, plus the strings VMO (`proto/src/spawn.rs:32-38`); the shell refuses any other count (:1369).
- What each stream is travels in the environment (`STDIN=tty`, `file:mode:off`; `fd.rs:1856`). A network socket there becomes a dead one (`spawn.rs:318`). File actions on descriptors past 2 are ENOSYS (:992).
- A message carries 253 handles at most, and a startup message 252, shared with mounts.

## The change

1. **Records** in a pure crate `fdbundle`: a header (version, count) then per description `{ kind, flags, numbers, body, handle count }`. A decoder that trusts nothing: unknown kinds, duplicate numbers, or missing handles refuse the record, not the program.

   | Kind | Handles | Body |
   |---|---|---|
   | File | connection, stream | path, mode |
   | Pipe, standard stream, socketpair | socket end | way, terminal |
   | eventfd | event, counter VMO (keep the handle: closed today, `fdkinds.rs:446-466`) | semaphore |
   | timerfd | timer | clock |
   | signalfd | none | mask (the receiver hears its own signals) |
   | epoll | none | per registration: descriptor, events, data |

2. **The sender** makes a channel pair, sets the capacity it needs (`channel_set_capacity`), writes records in messages of at most 253 handles, closes its end, and passes the other.
   Handles are duplicates with the rights the description has. It writes before the request is sent, so nothing waits for the new program.
3. **The carriers.** One flag bit in the spawn request says a bundle is there, as for the strings VMO (`sh.rs:1177-1185`). The shell and the launcher pass the handle on as startup role `Descriptors`, unopened.
   Agree the role's number with DL1's `ProgramImage` and `LoaderService` in `proto::startup`.
4. **The receiver** (`libc/src/start.rs`) reads to the end of the channel before `main`. A record for 0 to 2 wins over the stream roles, which stay for Rust programs. Epoll records are rebuilt last, by descriptor number; a registration whose descriptor did not come is dropped, as a close would do.
5. **`posix_spawn`:** run the file actions on a copy of the table made by `for_exec`, then bundle the copy: `addopen`, `addclose`, `adddup2` on any number, `addchdir_np`, and `POSIX_SPAWN_CLOEXEC_DEFAULT`'s absence documented. A failing action fails the call with its errno before anything starts.
6. **Working directory:** send it in the bundle as its handle and its root-relative path (USER-VIEW-SPEC 5: the cwd is a path plus its handle; `getcwd` reads the path), so a `chdir` is followed. This replaces OD118's "Its working directory is the asker's starting one" for programs started from C (OD439). T136 (2)'s first half is struck.
7. The `file:` forms of the environment variables, which libc writes for its children, go. **`tty` stays:** the shell is a Rust program, sends no bundle, and sets it for what it starts (`sh.rs:1977-1980`; read by `basic.rs:175` and `libc/src/start.rs:60`). Network sockets are added by SKT3; until then they are left out of the bundle.

**What this does to authority.** The program gives away only handles it holds. An already open file passes whatever the shell's mounts say, as on Unix. Write this in USER-VIEW-SPEC's amendment.

## Acceptance

- **Host:** `fdbundle/tests/roundtrip.rs`, and `fuzz.rs` over damaged bundles: never a panic, and every handle either used or closed (a counting fake). **Mutation check:** leak the handles of a refused record.
- **C, against the host** (`libc/tests/c/inherit.c`): a parent opens one of each kind at scattered numbers, execs a child that uses each; 5,000 descriptors pass; file actions in order, with a failing one.
- **Suite:** `a_started_program_uses_every_descriptor_it_inherits`, `a_launcher_never_reads_a_bundle` (its read counter), `a_program_that_dies_before_reading_its_bundle_leaks_nothing`.
- T136's items settled here are struck. Default review; Opus on `fdbundle`.
