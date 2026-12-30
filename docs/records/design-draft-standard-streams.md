# Design draft: one way for a program to receive its standard streams (2026-12-30)

A plan for the owner to decide on. Nothing is built or changed by it. Code was read as it is on `origin/epic/signals`
(8ac666e93). Nothing was booted. Claims are marked **[read]** (seen in the code or a spec), **[inferred]** (follows from
what was read, not run) or **[unchecked]**.

## 1. The answer

There should be one mechanism, and the system already contains it: the **descriptor table**, handed over as the
**descriptor bundle**. Standard input, output and error are descriptors 0, 1 and 2 of that table and nothing more, in every
program whatever its language, and whoever starts a program (the shell included) writes a bundle. The three stream roles of
the startup message, the three stream handles of the spawn request, the `STDIN=tty` environment markers, the stand-in
sockets, and the shell's file "pump" are then all deleted. No kernel ABI changes. This is what Unix, Plan 9, Redox and
Fuchsia do (stdio is entries 0 to 2 of the one table), it is what the `dynlink` epic already assumes (DL6: `libos.so`
owns the one descriptor table of every program, Rust programs included), and it is the only candidate that removes
mechanisms instead of adding a translation between them. The small fix that was proposed (`rt` reads the bundle for 0 to
2) is a correct first step only if the roles are then removed; on its own it leaves four of the five special cases
standing and adds a second bundle reader.

## 2. What exists today: not two mechanisms but three, plus two side channels

| | What it carries | Written by | Read by | Kinds it can carry |
|---|---|---|---|---|
| **A. Stream roles** (`Stdin`, `Stdout`, `Stderr` in the startup message) | one kernel handle each | the shell, `init`, tests | `rt` programs; the C library when no bundle came | a kernel socket only: the terminal or a pipe |
| **B. The bundle** (role `Descriptors`, a channel of records) | every open description at its numbers, flags, shared offsets, the working directory | the C library only | the C library only | everything: file, pipe, terminal, sockets, eventfd, epoll, ... |
| **C. The shell's pump** | a file made to look like a socket | the shell | nobody knows it is there | files, for anything the shell starts |
| side channel: `STDIN=tty`, `STDOUT=tty` in the environment | "this stream is the terminal" | the shell; the C library | the C library; some native programs | |
| side channel: `.` in the namespace plus `PWD` | the working directory | the shell | everyone, unless a bundle overrides it | |

So the picture "native programs use roles, C programs use the bundle" is incomplete. The roles can only carry sockets,
so the shell needs C: for `prog > f` it gives the program a socket, collects the bytes in its own memory, and writes the
file **when the program has ended**; for `prog < f` it reads the whole file into memory first and feeds it in **[read:
`init/src/bin/sh.rs` 2016-2200]**. That applies to C programs too, when the shell starts them, because the shell writes
no bundle.

The four directions, by what the started program sees on its standard streams:

| Starter → started | Terminal | Pipe | File | `/dev/null`, network or local socket | Descriptors above 2 | Working directory |
|---|---|---|---|---|---|---|
| shell → native | role; terminal-ness by env | role | pump (a socket) | file: pump | none exist | shell's, `.` + `PWD` |
| shell → C | role; terminal-ness by env | role | pump: `fstat` says pipe, `lseek` fails, `>>` is not atomic, a full disk is never reported to the program, the file is empty until the program ends | pump | none exist | shell's |
| C → native | role (a duplicate) | role | **lost**: a dead stand-in socket | **lost**: stand-in | **lost** | **the starter's first directory**, not its current one |
| C → C | bundle | bundle | bundle: the real file, shared offset, atomic append | bundle | bundle, close-on-exec honoured | bundle: after any `chdir` |
| `fork` | handles copied by the kernel; no message at all | | | | all | copied |

The defect that raised the question is the third row, and it is confirmed **[read]**: for a native child the C library
puts a real handle in the role only when the descriptor is a socket; otherwise it makes a socket pair and closes the far
end (`libc/src/spawn.rs` 1069-1098). A native `ls` then gets "reader gone" on its first write and exits 141
(`init/src/prog.rs` 43-53); a native `cat` sees end of input at once and exits 0. The bundle that holds the real file
arrives, and the native program never opens it.

Other things found on the way **[inferred from the code, not run]**:
- **Terminal detection is a claim in the environment, and it is wrong for standard error.** The shell sets only
  `STDIN=tty` and `STDOUT=tty` (`sh.rs` 2621-2629), and the C library marks descriptor 2 by the `STDOUT` marker
  (`libc/src/fd.rs` 669-677). So `prog 2> f` leaves `isatty(2)` true on a pump, and `prog > f` makes `isatty(2)` false
  on the real terminal.
- **The same fact has two encodings**: a bundle record says "terminal" with a flag bit (`fdbundle` `PIPE_TTY`); the roles
  say it with an environment string. The C library converts one to the other on every start (`spawn.rs` 1261-1299).
- **Every C-to-C start pays for both**: three duplicated handles for the roles, which the child closes again because
  the bundle wins (`libc/src/start.rs` 107-116).
- End of file and broken pipe are uniform where the object is a real kernel socket, and wrong where it is a pump or a
  stand-in. Close-on-exec and shared offsets exist only in B.

The detailed map is in the appendix.

## 3. What others do

(Primary sources read by a research pass on 2026-12-30; items it could not confirm are marked.)

- **Unix, Linux.** One table per process, in the kernel. `fork` copies it, `exec` keeps it, close-on-exec removes
  entries. 0 to 2 are a convention. The open description (offset, append, non-blocking) is shared. The cost: the kernel
  owns the table. Software relies on all of it: `posix_spawn` file actions in order, `make`'s jobserver descriptors,
  socket activation from descriptor 3, `gpg --status-fd`, `inetd` handing a socket as 0 to 2, `isatty` by asking the
  object.
- **Plan 9.** The same, even plainer: three separate per-process things, each inherited or copied by an `rfork` flag:
  the name space, the descriptor table, and the current directory. Stdio is "by convention"; the system is unaware of
  it. The terminal is a file in the name space (`/dev/cons`); `/fd/N` re-opens a descriptor.
- **Fuchsia** (the closest design: handles, no kernel table, no `fork`). One bootstrap message. A descriptor is an entry
  "handle of type FD, number N"; 0 to 2 are entries with N = 0, 1, 2 and **nothing else**; namespace directories are
  entries of another type in the same message. The library discovers what kind an object is by asking the object. It
  paid with: no `fork`/`exec`, and two holders of a file do not share an offset. This system already has both (kernel
  streams, OD394; the bundle's records per description), so it can take Fuchsia's shape without Fuchsia's costs.
- **Windows: the cautionary tale, and exactly this duality.** The OS passes three standard handles. The C runtime
  privately passes its whole descriptor table through a reserved startup field (`lpReserved2`). So descriptors above 2
  and the append flag reach only children that use the same runtime, a program without it sees three bare handles, and
  every other runtime (libuv, Cygwin) re-implements the private block by hand. That is rows 3 and 4 of the table above.
- **WASI.** Preview 1: 0 to 2 pre-opened like any descriptor. 0.2 made stdio three separate imports beside the
  filesystem, with three more for "is it a terminal"; its C library then had to build a descriptor table to stitch
  them back together. A second example of splitting them and paying for it in the library.
- **Redox.** Unix-like: the table is a kernel object that a userspace `fork` copies; stdio is not special.
- **Genode.** No descriptors in the base system; the optional C library builds 0 to 2 and any other number from one
  configuration format (`<fd id="3" .../>`), and its `fork` passes them the same way. **seL4** has no notion; it is
  left to the runtime.
- **Docker and Flatpak** (from general knowledge, **[unchecked]** against primary sources). Both give a container a
  restricted mount namespace **and**, separately, inherited open descriptors that come from outside it: the container's
  stdio are pipes or a pty the runtime made; a Flatpak app receives a file it cannot see by being handed the open file.
  Passing an open object is the sanctioned way to grant one thing outside the sandbox.

The pattern: every system with one mechanism treats 0 to 2 as ordinary entries. Both systems with two mechanisms had
them stitched back together in a library, and regret shows in the amount of code that does it.

## 4. The recommendation: one table, one hand-over

1. **Standard streams are descriptors 0, 1 and 2**, in every program. There is one descriptor table implementation,
   the C library's. DL6 already makes it a singleton of `libos.so` that Rust programs use through the `os` crate; this
   plan only says that a Rust program's standard streams come from there too, not from "a handle by role".
2. **The bundle is the only carrier.** Every starter that gives streams writes one: the C library (today), the shell,
   and the handful of tests and supervisors that start a program with output. The shell writes real records: a pipe
   record for a pipe or the terminal (with the terminal flag), a **file record for a redirect** (it opens the file and
   hands over the open file), and the working-directory record. `fdbundle`'s writer is a small pure crate with no
   dependency on the C library, so the shell can use it as it is **[read]**.
3. **The spawn request carries the bundle and no stream handles.** The shell and the launcher still forward it unread.
4. **A program started with no bundle has no descriptors.** That is right for daemons. (Whether a missing 0 to 2 is left
   closed, as Linux does, or filled with a dead end, as Fuchsia does, is question 5 below.)

**What it deletes** **[read: each exists today]**:
- roles `Stdin`, `Stdout`, `Stderr` (`proto/src/startup.rs`), and their use in about 45 places of the test suite;
- the three handles of `proto::spawn` requests, and `role_handle` and `stand_in` in `libc/src/spawn.rs`;
- `init_std`, `clear_std` and the rule "a bundle record wins over the roles" (`libc/src/fd.rs`, `start.rs`);
- the `STDIN=`/`STDOUT=`/`STDERR=tty` markers, their filtering and re-adding at each start, and the standard-error bug;
- the shell's pump: `PumpIn`, `PumpOut`, files held whole in the shell's memory, the store at exit (about 70 mentions
  in `sh.rs`);
- the working directory's second route (`.` in the namespace table and `PWD` as its carrier; `PWD` stays an ordinary
  environment variable).

**What it adds**: a bundle writer in the shell's host (pipe, file and directory records: a few hundred lines
**[inferred]**), and the move of the ordinary native commands onto the one table (below).

**Why this one.**
- *Simplicity*: from three mechanisms, two terminal encodings and two directory routes to one of each. All four
  directions become the same row of the table in section 2.
- *Compatibility*: a C program started by the shell gets real files on 0 to 2 (`lseek`, `fstat`, atomic `>>`, `ENOSPC`,
  output visible while it runs, `tail -f` on a log being written). Nothing a C program has today is lost: C to C is
  unchanged.
- *Capabilities*: nothing ambient is added. A program receives exactly the handles its starter held and chose to put in
  the bundle; the launcher and shell gain no trust. See section 5.
- *Least surprise*: `/bin/ls > f` works whoever runs it, and `isatty` is right.

**Native programs before `dynlink`.** Two ways to give today's native commands (`ls`, `cat`, `echo`, `ps`, `free`,
`fetch`, `ping`, ...; each 30 to 230 lines) the table:
- (X) build them on the C library's start, as `gzip` and the other C ports already are (`oslibc::run_main()`), and have
  them read and write descriptors 0 to 2. This is where DL8 takes them anyway. **[inferred: the library is an ordinary
  Rust crate they can link; not tried.]**
- (Y) a small reader in `rt` for descriptors 0 to 2 only (socket, file with a stream, file by message), deleted at DL8.
I recommend X: it is the end state, and Y is a second reader of an untrusted format. The shell, `init` and the daemons
do not need either: they have no inherited descriptors (the shell's terminal is its `Tty` role, a service handle).

**Cost at start**: one channel pair, one message and one read more for a shell-started program (C to C already pays it,
and stops paying for three duplicates). Not measured.

## 5. How it fits the namespace model

The assumptions I was given: (i) OS-ARCHITECTURE section 10: a per-process table of prefix to directory handle, in the
library, authority is the handles; (ii) the owner, 2026-12-02: a program's authority is its namespace plus what it
inherited at creation; (iii) proposed, not decided: a job's namespace is the default for its processes, copied by
`fork`, narrowed but never widened at a spawn; (iv) the owner, today: a bespoke namespace per job, passed down and
possibly reduced.

- **Streams and the namespace are two different things, and every comparable system keeps them apart.** A namespace
  entry is the power to open new things by name. A descriptor is one thing already open. Plan 9 has three separate
  inherited tables (names, descriptors, current directory); Fuchsia has two entry types in one message; containers have
  a mount namespace and inherited descriptors. So: one **hand-over** is right, one **table** is not.
- **A redirected stream outside the child's view is wanted, and is the model, not an exception.** `cat < secret` in a
  sandbox works because the starter, who can see `secret`, opened it and gave away that one open file. That is (ii)
  exactly, and USER-VIEW-SPEC already says it (amendment 2026-12-20, item 7: the policy "does not bound what it
  inherits"). Under the recommendation the child gets the real open file with the rights the starter chose (read or
  write on its stream). Under today's pump it gets only bytes, which is narrower but breaks software; a starter who
  wants to give only bytes can still give a pipe.
- **The working directory is its own thing**: an open directory plus a path, as Plan 9's "dot". It is not a namespace
  entry (it grants nothing the namespace or an inherited handle did not) and it need not be reachable by name. It is
  already a bundle record; the recommendation makes that its only route. `..` cannot climb out of it (section 10).
- **Does narrowing hold in all four directions today? [read]** Not by the starter. The namespace of every started
  program is built by **the shell**, as broker, from its own policy intersected with what it remembers the asker
  holding (`ns_push`, `may_pass_on`, the `Broker`'s `mounts`: `sh.rs` 379-404, 474-510; `shell-core/src/lib.rs`
  188-195). A C program's `posix_spawn` or `exec` cannot remove a mount for its child: the request has no field for
  it. Only the shell's `confine` narrows. `fork` copies everything, as on Unix. Descriptors are the opposite: the
  starter narrows them itself (close-on-exec, `addclose`) and the shell cannot see them. The shell's record of what a
  program holds is by name, kept beside the program, not derived from it.
- **Where the recommendation helps the model.** It leaves a clean seam: the startup message holds what the *broker*
  decides (arguments, environment, service roles, today the namespace); the bundle holds what the *starter itself*
  hands on from its own holdings, forwarded unread. If namespaces become something the starter holds and passes down
  narrowed (iii, iv), a mount is one more record kind in the bundle beside the working directory, and the namespace
  entries leave the startup message. Then one hand-over carries both parts every program needs. Nothing in this plan
  has to be redone for that, and I do not propose doing it now.
- **Where a candidate would make the model harder.** The pump: it makes a stream depend on the shell staying alive and
  on the *shell's* namespace at the time the program ends, not on what the child was given. The roles: they keep a
  second, lossy route that any namespace change would have to be taught about. Candidate (b) below: a translator has to
  open bundles, so some intermediary gains the trust that "forwarded unread" was designed to avoid.
- **What the recommendation relies on**: (i) and (ii) only. It does not rely on (iii) or (iv), and does not need the
  spawn broker to stay or to go.

## 6. Alternatives rejected

- **(b) Keep both, translate at one boundary.** The only places are the shell or the launcher, and either would have to
  open the bundle, against the approved rule that they forward it unread. A file cannot be translated into a role
  without a pump, so C stays. Two formats, one translator, one pump: more than today.
- **(c) `rt` learns to read the bundle (the proposed fix), and stop there.** Fixes row 3 only. Rows 1 and 2 keep the
  pump and the environment markers, the roles stay, and there are now two readers of the bundle. Acceptable only as
  the first slice of the recommendation (it is option Y above).
- **(a') Fuchsia's exact shape: descriptor entries inside the startup message.** It would mean the launcher and the
  shell parse and bound them, and a description that needs several handles and shared flags does not fit "one handle
  per entry". OD428 chose a separate channel for those reasons, and they still hold.
- **(d) One kernel stream object for pipes, files and the terminal**, so that a bare handle can be read and written
  with no library. Attractive, but it is a kernel ABI change before the freeze, it does not cover files with no stored
  data (`/dev/null` is served by message) or network sockets, and numbers, close-on-exec and flags would still need
  the table and the bundle. It removes no mechanism above the kernel.

**The strongest argument against the recommendation.** It makes the C library's descriptor table part of every ordinary
program, so the small Rust program that needs "three handles and nothing else" no longer exists, and it does so before
`dynlink` has made that cheap. And a shell redirect then hands the child a real file (it can `fstat`, truncate or map
it) where the pump handed over bytes only. I think both are right (the first is DL6's ruling already, the second is
Unix's and USER-VIEW-SPEC's rule), but they are real changes of character, not tidying.

## 7. Spec text that would need the owner's permission

Nothing under `docs/specs/` has been touched. These would become dated amendments.

1. **S4-SPEC, amendment 2026-12-20 (second), item 1**: "A C program that starts another passes its descriptors as one
   handle" → "A program that starts another passes its descriptors as one handle".
2. **Same, item 3**: "The request still carries the three standard-stream handles." → "The request carries no
   standard-stream handles: descriptors 0 to 2 are records of the bundle." And "The stages the shell starts for itself
   (section 8) carry no bundle." → "The shell writes a bundle for every program it starts: its three standard streams
   (a pipe's end, the terminal, or the open file of a redirection) and its working directory."
3. **Same, item 4**: "The roles `STDIN`, `STDOUT` and `Stderr` stay, for programs without the C library." and "A record
   for descriptor 0, 1 or 2 wins over the stream roles." → "The roles `STDIN`, `STDOUT` and `Stderr` are withdrawn.
   A program's standard streams are descriptors 0, 1 and 2 of its bundle, whatever its language. A program started
   with no bundle has no descriptors."
4. **S4-SPEC section 5** (the role list, line ~105) and **section 4's authority table** (lines 72-75, "STDIN/STDOUT
   sockets"), and **section 8** (lines ~278-290, pipelines give each stage `STDIN` and `STDOUT`): the same change of
   words: "descriptors 0 and 1, in the bundle".
5. **S7-SPEC amendment (line ~434)**: "`isatty(fd)` is true when `fd`'s description is the terminal: a standard stream
   the shell marked with `STDIN=tty` or `STDOUT=tty`, or ..." → "... is the terminal: its bundle record says so". And
   line 75's `STDIN=tty` / `STDOUT=tty` sentence is withdrawn.
6. **USER-VIEW-SPEC, amendment 2026-12-20, item 6**: "a program started by a C program gets its starter's current
   directory, after any `chdir`, in the bundle; any other program gets the startup message's `.`" → "every program gets
   its starter's current directory, after any `chdir`, in the bundle".
7. **SHELL-SPEC R1** needs no change; a sentence could be added: "A redirection hands the program the open file itself."

Not a spec, but to be changed with it: work item DL6's list for the `os` surface says "startup (args, env, handle by
role)"; standard streams should be absent from that list before `LIBOS_1` is fixed.

## 8. Work breakdown

Each slice has a check that can be run; the first two are written before the code. All are boot checks in the suite or
the shell transcript unless said otherwise.

1. **The acceptance tests, failing.** From BusyBox `sh`: `/bin/ls > f; cat f` shows the listing and status 0;
   `/bin/cat < f` prints `f`; `/bin/echo x > /dev/null` exits 0; `cd /tmp; /bin/ls` lists `/tmp`. From `ish`:
   `busybox sh -c 'echo a; sleep 1; echo b' > f &` and `f` holds `a` before the job ends; `busybox dd if=f bs=1 skip=1`
   on `< f` seeks; `busybox sh -c '[ -t 2 ]' 2> f` is false and `> f` leaves `[ -t 2 ]` true. All fail today.
2. **Native commands on the one table** (option X, or Y if the owner prefers). Check: the BusyBox half of slice 1
   passes. Host test: a bundle with a file on 1 and a pipe on 0 is read by the native start path.
3. **The shell writes a bundle** for every program it starts, with real file records, and the pump is deleted. Check:
   the `ish` half of slice 1 passes; the existing shell transcripts and pipeline tests stay green; a grep check that
   `PumpIn`, `PumpOut` are gone.
4. **Withdraw the roles and the markers.** `proto::startup` loses the three roles, `proto::spawn` the three handles,
   the C library `role_handle`, `stand_in`, `init_std` and the environment markers; tests get a one-line helper that
   makes a three-record bundle. Check: the feature gate builds with the roles removed from the enum (nothing can still
   use them); `proto`'s golden files updated and read; a suite test that a program started with no bundle has no
   descriptor 0 to 2 (or the dead end of question 5).
5. **The working directory by one route.** `.` leaves the namespace entries the shell writes. Check: `cd` then a
   relative open in all four directions; `getcwd` agrees.
6. **Independent review** (fresh context) of slices 2 to 5 against INVARIANTS and the bundle's "the reader trusts
   nothing" rule, since the shell is a new writer and native commands are new readers.

Order: 1, 2 (fixes the reported defect on its own), 3, 4, 5, 6. Rough size **[inferred]**: 2 is small with X; 3 is the
largest (the shell's host and its tests); 4 is wide and shallow (the 45 test sites). One small epic, or riding on
`signals` as code-touching fixes. It should land before DL6 fixes the `os` surface. No locking is touched in the kernel;
the shell and C library changes add no lock, wait or retry that I can see (to be checked against CONCURRENCY.md in the
slices: the shell holds open files where it held buffers, and must close its copies after the start as it does for
pipes).

## 9. Questions only the owner can answer

1. Withdraw the stream roles outright? It reverses an approved sentence ("the roles stay, for programs without the C
   library").
2. When: before `dynlink` (my recommendation, so `LIBOS_1` never contains "stdio by role"), or as part of DL6/DL8?
3. Native commands now: on the C library's start (X), or a small `rt` reader until DL8 (Y)?
4. A shell redirect hands over the real open file (the child can `fstat`, truncate, map it), as on Unix. Confirm.
5. A program whose starter gave no descriptor 0, 1 or 2: left closed (Linux; the next `open` gets that number) or
   filled with a dead end (Fuchsia; safer)? I lean to the dead end.
6. The working directory travels only in the bundle and leaves the namespace entries. Confirm.

## Appendix: the map, with places

All **[read]** on `origin/epic/signals` unless marked.

**Mechanism A, the roles.**
- Defined: `proto/src/startup.rs` 52-55 (`Stdin = 1`, `Stdout = 2`), `Stderr = 17`, `Descriptors = 64` (line 169).
- Written by the shell: `init/src/bin/sh.rs` 2593-2599 (three roles, then `Descriptors` if the request had a bundle);
  the handles come from `forward_stream`, 2016-2041 (terminal or pipe: a duplicate with read or write; a file: a pump).
- Written by the C library for a child: `libc/src/spawn.rs` 1082-1098 (`role_handle`: a duplicate if the descriptor is
  a socket, else `stand_in`, 1069-1080), sent as the request's first three handles, 1275-1299; `proto/src/spawn.rs`
  4-6 and 31-33.
- Read by native programs: `rt/src/startup.rs` 38-41 (`Env::handle`), `init/src/prog.rs` 20-30; output and the exit
  141 convention, 43-53; I/O is socket calls only, `rt/src/io.rs`.
- Read by the C library: `libc/src/start.rs` 58-64 → `init_std`, `libc/src/fd.rs` 658-679.

**Mechanism B, the bundle.**
- Format and kinds: `fdbundle/src/lib.rs` 1-21 and 189-248 (file, pipe, event, timer, signal, pid, memfd, unix, epoll,
  socket, alias, working directory, and what an `exec` keeps).
- Written: `libc/src/bundle.rs` (`send`; module text 1-15), from the descriptors without close-on-exec.
- Forwarded unread: `sh.rs` 2573-2581; S4-SPEC amendment 2026-12-20 (second) items 3 and 5.
- Read: `libc/src/start.rs` 107-116 (`clear_std`, then `bundle::receive`, `libc/src/bundle.rs` 661); the working
  directory's record replaces `.`.
- A native program never reads it: no use of `Role::Descriptors` outside `libc/` and the tests (search of the tree).
  **[inferred]** The unread channel and the handles in it stay open until the native program ends.

**Mechanism C, the pump.** `sh.rs` 42-78 (`Obj::FileR { data }`, `FileW { buf }`, `PumpOut`, `PumpIn`), 2043-2137
(making them), 2140-2200 (`service_pump_out`, `settle_pumps`, `store_pump`: the file is written when the writers are
gone, and a failure is said by the shell, not returned to the program). In no spec (search of `docs/specs/` for
"pump": nothing).

**Terminal detection.** Shell: `sh.rs` 2621-2629 (`STDIN=tty` if input is the shell's terminal, `STDOUT=tty` if
output is; nothing for error). C library, reading: `start.rs` 61-62, `fd.rs` 669-677 (descriptors 1 and 2 both by
`tty_out`). C library, writing for a child: `spawn.rs` 1261-1290 (strips the caller's markers, adds its own from each
description's flag). Bundle: flag `PIPE_TTY` (`fdbundle` flags; `libc/src/bundle.rs` 120, 764). Terminal modes and size
are asked of the shell on the spawn channel (`libc/src/term.rs` 1-8).

**Working directory.** Shell: `sh.rs` 2563-2567 (the asker's `cwd_path` as the `Broker` recorded it, or the shell's own;
opened read and enumerate only), 2618 (`PWD`). C library: `start.rs` 83-88 (`.` and `PWD`), 107-116 (the bundle's
record replaces them). OD439 (3) and USER-VIEW-SPEC amendment 2026-12-20 item 6 require the starter's current directory
for a C-started program; a native child gets the `Broker`'s.

**Files and `/dev/null`.** A stored file is a connection plus a kernel stream (offset and append in the kernel, shared:
`libc/src/fd.rs` 14-20; OD394). A file with no stored data (`/dev/null`, `/dev/zero`, `/dev/urandom`) is read and
written by message (`fd.rs` 21-23). Pipes and the terminal are kernel sockets. So a reader of descriptors 0 to 2 needs
three ways to move bytes; the C library has all three, `rt::io` has one.

**`fork`, `exec`, `posix_spawn`.** `fork`: the kernel copies the handles, no message (`libc/src/fork.rs` 1-30).
`exec` and `posix_spawn`: a request to the shell with the bundle (`spawn.rs` 1225-1330); file actions run on a copy of
the table first (USER-VIEW-SPEC amendment 2026-12-20 item 5).

**Namespace narrowing.** `sh.rs` 474-510 (`ns_push`), `shell-core/src/lib.rs` 186-195 (`may_pass_on`: name, source and
writability against what the asker holds), `sh.rs` 379-404 (`Broker`: `mounts`, `confined`, `cwd_path`), 2660-2760 (the
entries built for each start). `proto::spawn::Request` has the program, arguments and environment only.

**The planned end state this leans on.** USER-VIEW-SPEC amendment 2026-12-17 ("The program boundary is `libos.so`";
"Rust programs use it through the static `os` crate"); work items DL0 item 7 and DL6 ("owns every per-process
singleton: ... the namespace and descriptor tables"), DL8 ("every program but init links dynamically against
`libos.so`").

**Not checked.** No boot was run, so the behaviours in section 2 marked inferred are readings of the code. `consoled`,
`sessiond` and `pidd` were not read beyond their roles in the paths above; nothing in the recommendation changes them
**[inferred]**. How Fuchsia carries its working directory was not confirmed. The Docker and Flatpak statements are from
general knowledge.

## Note, 2026-12-30 (later the same day): adopted, and the open questions answered

The owner adopted this design ("Yes, adopt it"; OD498). Questions 1, 2, 4 and 6 of section 9 follow from that. Question 3: native commands
run on the C library's start. **Question 5 is answered, and not as section 4, item 4 left it:** a program never starts with descriptor 0, 1 or
2 empty; its runtime puts a dead end there at every start, which behaves as `/dev/null` (the owner: "follow Fuchsia here and put in a 'dead
end'"; a write is dropped). The approved spec text is in `docs/records/spec-drafts-2026-12-30-streams.md`, and the work is the epic
`one-table` (`work/OT0.md`).
