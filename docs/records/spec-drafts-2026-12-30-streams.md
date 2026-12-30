# Spec amendments of 2026-12-30, approved: one descriptor table, handed over as the bundle, for every program

**Approved by the owner on 2026-12-30.** Asked "Do you approve the six redirection amendments as written?", with the dead end's two choices put
to them (a write dropped, or refused with an error), the owner answered "Approve as written": the six texts below, with answer A (a write to a
dead end is dropped). Each goes to the end of its spec word for word, with an approval paragraph in place of the placeholder line; the only
other change is an ordinal (draft 6 is SHELL-SPEC's second amendment of the day, not its third, since one signals draft for that spec was not
an amendment). The design is `docs/records/design-draft-standard-streams.md`, adopted the same day ("Yes, adopt it"); the decision is OD498.
Specs and code were read on `origin/epic/signals` (8ac666e93). Nothing was run.

In each draft, a block quote under "Today" is the spec's own sentence, and the text between the lines is the proposed amendment.

| # | Spec | Draft |
|---|---|---|
| 1 | S4-SPEC | Every program's descriptors travel in the bundle; the stream roles and the request's stream handles are withdrawn |
| 2 | S4-SPEC | The shell writes a bundle; a redirection hands over the open file; older sentences of section 8 |
| 3 | S4-SPEC | The dead end: a program never starts with descriptor 0, 1 or 2 empty |
| 4 | S7-SPEC | `isatty` goes by the description, not by the environment |
| 5 | USER-VIEW-SPEC | The working directory is inherited one way; what the default namespace's "standard input, output and error" are |
| 6 | SHELL-SPEC | A redirection is the open file |

The amendment numbers follow the amendments of `spec-drafts-2026-12-30-signals.md`, which landed first (#1658).

## The one question that was put to the owner (answered: A)

**What does a write to a dead end do (draft 3, item 2)?** The owner said to follow Fuchsia. Fuchsia's dead end **accepts a write and drops
it, silently**. That differs from the owner's usual preference for loud errors, so it is put here and not chosen quietly.

| | A. Dropped (Fuchsia; also musl, OpenSSH, BusyBox's own repair, and `/dev/null` on Linux) | B. Refused with `EBADF`, no signal (glibc for set-user-ID programs; gnulib, so GNU `tar`) |
|---|---|---|
| A service that logs to standard error | lives; the line is lost | lives; the call returns an error it ignores |
| A program that checks its writes (GNU tools at exit, BusyBox) started with no output | exits 0 | exits with "write error" |
| `prog >&-` at a shell (the starter closed it on purpose) | quieter than Linux: succeeds | as Linux: `EBADF` |
| One sentence | "a dead end behaves as `/dev/null`" | "a dead end reads as empty and cannot be written" |

*Recommended:* **A**, as the owner said. A service on Linux is started with `/dev/null` there by convention, so A is what off-the-shelf
software already meets, and it is one sentence. B is louder and does not kill a logging service either; its cost is that a careful program
started with no output reports a failure for output nobody asked it to keep. The draft is written for A; B changes one sentence of item 2.

## How the six questions of the design draft are answered here

1. **The stream roles are withdrawn outright** (draft 1, item 3). Follows from the adoption.
2. **Built before `dynlink`.** Follows from the adoption. So the `os` surface of DL6 never has standard streams by role; the work item
   that withdraws the roles (OT6) changes DL6's wording.
3. **Native commands run on the C library's start** (my recommendation; "Question 3" below says what reading could and could not tell).
   No spec text depends on it: the specs say "every program", not how a Rust program is linked.
4. **A redirection hands over the real open file** (draft 2, item 2; draft 6). Follows from the adoption.
5. **A program never starts with 0, 1 or 2 empty: a dead end is put there** (draft 3). Decided by the owner on 2026-12-30: "For programs
   w/o input or output, we should follow Fuchsia here and put in a 'dead end'." Details under "Question 5" below.
6. **The working directory travels only in the bundle** (draft 5). Follows from the adoption.

### Question 5: the dead end, pinned down

**What Fuchsia's does** (primary sources, read 2026-12-30: `sdk/lib/fdio/unistd.cc`, `sdk/lib/zxio/null.cc`). When no handle was given for
0, 1 or 2, the library's start makes a "null" object and puts it there. A read succeeds with 0 bytes (end of file). A write reports every
byte written and drops them. Close succeeds. It holds no handle. Everything else is the library's default: `isatty` false; attributes and
seeking not supported; nothing to wait on. What its `fstat` and `poll` give a program could not be confirmed.

**What glibc puts there** (`csu/check_fds.c`), only for set-user-ID programs: `/dev/full` opened write-only at 0 and `/dev/null` opened
read-only at 1 and 2, deliberately the wrong way round so that any use fails, "so that the SUID program we are about to start does not
accidentally use this descriptor". musl in the same case opens `/dev/null` read-write (silent). gnulib's `stdopen`, which GNU `tar` calls
at start, does as glibc.

**Where it is filled in:** one place, the runtime's start, after the bundle has been read and before the program's own code. No starter
can forget it, because no starter does it. It needs no handle, no kernel object and no server.

**When:** at every program start, an `exec`'s new program included, and also when the starter closed 0, 1 or 2 on purpose before `exec`
or `posix_spawn`. POSIX allows exactly this (Issue 8, `exec`): "If file descriptor 0, 1, or 2 would otherwise be closed after a successful
call to one of the exec family of functions, implementations may open an unspecified file for the file descriptor in the new process
image." The `posix_spawn` page has the same sentence for `posix_spawn` and `posix_spawnp`. POSIX adds that a program executed with them
closed is in a "non-conforming" environment, and that applications "should not rely on" either behaviour.

**A running program is not touched.** `close(0)` followed by `open` still gives 0 (POSIX 2.6: "the lowest numbered available ... file
descriptor"). The fill happens once, at start. This idiom gets a test (OT1).

**Where it goes beyond Fuchsia.** For `fstat`, `poll` and `lseek`, where Fuchsia's answer is "not supported" or unknown, the draft says
"as `/dev/null`": `fstat` a character device, always ready, `lseek` 0. Reason: programs we run call `fstat(0)` at start and treat a
failure as an error (GNU `sort`, `tail`, `wc`, `dd`, `split`, `shuf`), and a descriptor that is never ready would hang a `poll` loop.

**Does anything we run rely on seeing 0 to 2 closed at start?** None found. Searched the ported sources (`third_party/fetched/`: BusyBox,
dash, gzip, kilo, GNU tar, coreutils, tcc; and Lua): every place that looks at whether 0 to 2 are open does so to **repair** them.
BusyBox's `bb_sanitize_stdio` (init, inetd, `tcpsvd`, `script`, others) opens `/dev/null` there; GNU `tar` calls `stdopen`; gzip's `error`
only skips a flush. Both repairs tolerate finding them already open. SQLite was not searched line by line (one hit on `F_GETFD`, for
close-on-exec). Not checked: the POSIX test suite's own expectations (`posixtest`), which may include a test that passes a closed
descriptor across `exec`; if one does, it tests what POSIX leaves to the implementation.

### Question 3: what reading could tell about native commands on the C library's start

- **It links.** The C library (`libc/`, crate `oslibc`) is an ordinary Rust library that every C port already links; a port's whole Rust
  side is `oslibc::run_main()` (`init/src/bin/gzip.rs`), and `init/Cargo.toml` already depends on it. A native command becomes a Rust
  `main(argc, argv)` that the library calls.
- **Size.** From binaries built on 2026-12-17 (older than this branch; the only ones at hand): `echo` 68 KB and `cat` 76 KB native; `kilo`,
  a 1,300-line C editor on the library, 284 KB. So a small command grows by at most about 200 KB while programs are static, about 3 MB
  over the fifteen or so commands in the boot image. CLAUDE.md says binary size is not a goal, and DL8 makes the library one shared copy.
- **Start-up.** The library's start does, beyond what `rt` does today: one call to the process server (`pids::init`, a `HELLO` with the
  signal sets), the clock page, the namespace table, the bundle read, and buffering set-up (`libc/src/start.rs`). No thread is made at
  start that I could find. It is what every C program already pays, each BusyBox applet included.
- **A gain not asked for:** native commands then have signals, job control and descriptors above 2 like any C program.
- **Could not tell without trying:** the start-up time in numbers; whether any native command relies on something the library's start
  takes over (the heap hooks, its own reading of the startup message for a service role); and whether `probe`, `bomb`, `hog`, `ipchog`,
  `forkbomb` and `crash`, which exist to hit limits and faults, still hit what they test once the library is linked. OT2 says to check
  each and to measure.

## Order with draft 9 of the signals drafts ("a program may write where it can see")

Both change what a program's `.` is. Draft 9 changes its **rights** (writable where the place is and the starter may write). These drafts
change its **route** (a record of the bundle, not an entry of the startup message's namespace).

- **Draft 9 lands first.** It is a small change in the shell and gives the rule. Draft 5 below then refers to it for the rights and
  replaces only the route. The texts below are written for that order.
- They agree as follows. Draft 9's items 1, 2 and 4 stand. Its replaced sentence "a fresh `CWD` connection (`"."`) with the rights of the
  amendment of 2026-12-30 (fifth)" is replaced again by draft 2, item 4 below, which keeps the reference to those rights.
- Draft 9's `sh.rs` step 2 ("for a program started by a program, it asks only if the starter's own `.` is recorded as writable") and
  step 4 (`ns_push` records whether `.` is writable) are needed only until OT7: a program started by a program then gets the starter's
  own directory connection, which cannot have more rights than the starter holds. That is already so today from a C program to a C
  program.
- One consequence to know: what such a program makes in its working directory is charged where the starter's connection is charged, not
  to an account of its own (draft 9, item 4, says "its own account", which holds for what the shell starts). Draft 5, item 3 says both.
- **If draft 9 is not approved**, read "with the rights of the amendment of 2026-12-30 (fifth)" below as "read-only", today's rule.

---

## Draft 1. S4-SPEC: every program's descriptors travel in the bundle

**Today** (amendment 2026-12-20 (second), items 1, 3, 4 and 6):

> A C program that starts another passes its descriptors as **one handle**: a channel end, the **bundle**.

> The request still carries the three standard-stream handles.

> The stages the shell starts for itself (section 8) carry no bundle.

> The roles `STDIN`, `STDOUT` and `Stderr` stay, for programs without the C library.

> The C library reads the bundle before `main`, to the end of the channel

> A record for descriptor 0, 1 or 2 wins over the stream roles.

> "(per request) the image VMO, STDIN/STDOUT sockets, directory connections, a descriptor bundle"

---

### Amendment 2026-12-30 (sixth): one descriptor table for every program, handed over as the bundle — **user-approved**

*(The approval paragraph is written when the owner approves.)*

It changes the amendment of 2026-12-20 (second) and sections 4 and 5.

1. **Every program has one descriptor table, and the bundle is the only way it is handed over.** A program's standard input, output and
   error are descriptors 0, 1 and 2 of that table and nothing else, whatever language the program is written in. In item 1 of the
   amendment of 2026-12-20 (second), "A C program that starts another" becomes "A program that starts another".

2. **The spawn request carries the bundle and no stream handles.** "The request still carries the three standard-stream handles." becomes
   "The request carries no standard-stream handles: descriptors 0 to 2 are records of the bundle." The bundle's place among the
   request's handles is `proto::spawn`'s golden.

3. **The stream roles are withdrawn.** The roles `STDIN`, `STDOUT` and `Stderr` leave the startup message; their numbers are not used
   again. "The roles `STDIN`, `STDOUT` and `Stderr` stay, for programs without the C library." and "A record for descriptor 0, 1 or 2
   wins over the stream roles." no longer hold. No environment string says what a standard stream is (S7-SPEC, amendment of 2026-12-30).

4. **Who reads it.** "The C library reads the bundle before `main`" becomes "The program's runtime reads the bundle before the program's
   own code runs". The rest of that item stands: to the end of the channel, the reader trusts nothing, a refused record never refuses
   the program.

5. **Section 4, the authority table.** The launcher's row reads "(per request) the image VMO, directory connections, a descriptor
   bundle". The shell's row, "tty socket (as STDIN and STDOUT, duplicated)", reads "tty socket (its terminal, role `Tty`)". The row of
   `ls`, `cat`, `echo`, "STDIN, STDOUT; `CWD` ...", reads "a descriptor bundle (descriptors 0 to 2, the working directory)", and its
   rights column, "socket R or W only", reads "each description as the starter gave it".

6. **Section 5, the roles.** In "Roles: `STDIN=1`, `STDOUT=2` (stderr is `STDOUT`), `SERVICE_FS=3`, ...", the first two and the
   parenthesis are withdrawn (item 3).

---

**For the owner:** every program, Rust or C, gets its input, output and error the same single way, as entries 0, 1 and 2 of the list of
open things its starter hands it.

---

## Draft 2. S4-SPEC: the shell writes a bundle, and a redirection is the open file

**Today** (section 8, and the amendment of 2026-12-20 (second), item 3):

> For each stage the shell sends `Spawn` with the image VMO from `GetVmo` of `/bin/<name>` (it never gives the launcher a path), `STDIN` and
> `STDOUT` (sockets), a fresh read-only `CWD` connection (`"."`), the args, an empty environment, and nothing else.

> For `a | b | c` the shell creates `n-1` socket pairs; each stage gets `STDIN` and `STDOUT`: stage *i*'s `STDOUT` is one end of pair *i*
> (narrowed to write-only), stage *i+1*'s `STDIN` the other (read-only); the first `STDIN` and last `STDOUT` are the tty socket (duplicated).

> A writer to a closed pipe gets `PEER_CLOSED`; `rt` turns that into exit code `141` for the program and the shell does not mention it.

> The shell neither reads nor opens the bundle. It passes it to the launcher as the role `Descriptors`.

---

### Amendment 2026-12-30 (seventh): the shell writes a bundle for what it starts — **user-approved**

*(The approval paragraph is written when the owner approves.)*

It changes section 8 and adds to the amendment of 2026-12-30 (sixth).

1. **The shell writes a bundle for every program it starts itself.** It holds a record for each of descriptors 0, 1 and 2 and the
   working-directory record:
   - a pipe's end, as a pipe record, with the right to read or to write only;
   - the terminal, as a pipe record marked as the terminal;
   - **the open file of a redirection**, as a file record;
   - `>[2=1]` as one description at two numbers.

2. **A redirection hands the program the open file itself.** For `> f`, `>> f` and `< f` the shell opens the file and gives the program
   the file's connection and its stream, with the right to write or to read. The program's reads and writes go to the file as they are
   made. The shell is not between the program and the file, holds none of the data, and keeps no copy of the file open once the program
   has started. `>>` is the stream's append mode, so each write is at the end. What the file's server refuses (no room, a quota) is the
   program's own error at its own write.

3. **A bundle the shell is asked to pass on stays unread.** "The shell neither reads nor opens the bundle. It passes it to the launcher
   as the role `Descriptors`." stands for a program started through the spawn grant. The shell looks only inside bundles it wrote.

4. **Section 8, sentences replaced.**
   - "`STDIN` and `STDOUT` (sockets), a fresh read-only `CWD` connection (`"."`)" (as the amendment of 2026-12-30 (fifth) left it:
     "a fresh `CWD` connection (`"."`) with the rights of the amendment of 2026-12-30 (fifth)") becomes "a descriptor bundle: descriptors
     0, 1 and 2, and a working-directory record whose connection is fresh and has the rights of the amendment of 2026-12-30 (fifth)".
   - "each stage gets `STDIN` and `STDOUT`: stage *i*'s `STDOUT` is one end of pair *i* (narrowed to write-only), stage *i+1*'s `STDIN`
     the other (read-only); the first `STDIN` and last `STDOUT` are the tty socket (duplicated)" becomes "each stage's bundle has
     descriptor 1 at one end of pair *i* (write only) and the next stage's descriptor 0 at the other (read only); the first stage's
     descriptor 0 and the last stage's descriptors 1 and 2 are the terminal".
   - "`rt` turns that into exit code `141` for the program" becomes "the program ends as a broken pipe ends a program on Linux (`SIGPIPE`,
     or `EPIPE` where it is ignored), which the shell sees as status 141".

---

**For the owner:** `prog > file` gives the program the real file, so the file fills as the program runs, appending is exact, and a full
disk is the program's error, as on Linux.

---

## Draft 3. S4-SPEC: the dead end

**Today.** No spec says what descriptors 0 to 2 are when nothing was given. The amendment of 2026-12-20 (second), item 4, says of a refused
record only:

> its handles are closed and the program starts without it.

and USER-VIEW-SPEC (amendment 2026-12-20, item 2):

> A descriptor marked close-on-exec is not passed, a standard stream included.

---

### Amendment 2026-12-30 (eighth): a program never starts with descriptor 0, 1 or 2 empty — **user-approved**

*(The approval paragraph is written when the owner approves.)*

1. **The dead end.** When a program starts, each of descriptors 0, 1 and 2 that its bundle did not give it is a **dead end**. So is each
   of them in a program started with no bundle. This holds for every start, the new program of an `exec` included, and whatever the
   reason nothing was given: the starter had none, closed it, marked it close-on-exec, or its record was refused. (POSIX allows it: "If
   file descriptor 0, 1, or 2 would otherwise be closed after a successful call to one of the exec family of functions, implementations
   may open an unspecified file for the file descriptor in the new process image", and the same for `posix_spawn`.)

2. **A dead end behaves as `/dev/null` does.** A read is the end of the file. A write is accepted and dropped. `fstat` says a character
   device, `isatty` says no, `poll` says ready to read and to write, and `lseek` answers 0. `dup`, `dup2`, `fcntl(F_GETFD)` and `close`
   work as on any descriptor.

3. **It is nothing but a number taken.** A dead end holds no handle, no kernel object and no connection, and reaches no server, `/dev`
   included. It gives the program no authority.

4. **It is put there in one place**: by the program's runtime at start, after the bundle has been read and before the program's own
   code runs. No starter does it and none can leave it out.

5. **Only at start.** A running program that closes 0, 1 or 2 has that number free, and its next `open`, `dup` or `socket` takes the
   lowest free number as always.

6. **A dead end is not handed on.** A bundle has no record for one. The program started gets dead ends of its own by item 1, at 0, 1
   and 2 only.

---

**For the owner:** a program that was given no input or output reads "nothing" and writes "nowhere", so the first file it opens can never
silently become its standard output; closing and reopening standard input inside a running program works as it always has.

---

## Draft 4. S7-SPEC: `isatty`

**Today** (section 3; the implementation note of S7a; and the amendment that replaced the first):

> `isatty(fd)` is therefore `STDIO=tty && fd < 3`

> The shell passes `Role::Stderr` (a duplicate of stdout, so stdout handles now carry DUPLICATE) and sets `STDIN=tty` / `STDOUT=tty` for
> the stages that are the terminal; `basic` honours `STDIN=tty` for Ctrl-D.

> "`isatty(fd)` is true when `fd`'s description is the terminal: a standard stream the shell marked with `STDIN=tty` or `STDOUT=tty`, or
> an inherited description whose record says it is the terminal, at any number". A `dup` of the terminal is the terminal.

---

### Amendment 2026-12-30: a description is the terminal if its record says so — **user-approved**

*(The approval paragraph is written when the owner approves.)*

1. "`isatty(fd)` is true when `fd`'s description is the terminal: a standard stream the shell marked with `STDIN=tty` or `STDOUT=tty`,
   or an inherited description whose record says it is the terminal, at any number" becomes "`isatty(fd)` is true when `fd`'s description
   is the terminal: an inherited description whose record says so, at any number". A `dup` of the terminal is the terminal, as before.

2. Each of descriptors 0, 1 and 2 is the terminal or not by its own record. Standard error does not go by standard output.

3. The environment strings `STDIN=tty`, `STDOUT=tty` and `STDERR=tty` are withdrawn. No program sets them and none reads them; a
   program that finds one in its environment gives it no meaning. The role `Stderr` is withdrawn with `STDIN` and `STDOUT` (S4-SPEC,
   amendment of 2026-12-30 (sixth)).

---

**For the owner:** "am I writing to a screen?" is answered for each of input, output and error separately and correctly, so `prog 2> log`
no longer makes the program think its errors go to the terminal.

---

## Draft 5. USER-VIEW-SPEC: the working directory, and the default namespace's streams

**Today** (amendment 2026-12-20, item 6; section 15, Q12):

> "inherited: a program started by a C program gets its starter's current directory, after any `chdir`, in the bundle; any other program
> gets the startup message's `.`".

> the current directory's subtree, standard input, output and error, and a few `/dev` entries (`null`, `zero`, `urandom`, `tty`)

---

### Amendment 2026-12-30 (fourth): every program inherits its working directory in the bundle — **user-approved**

*(The approval paragraph is written when the owner approves.)*

It changes item 6 of the amendment of 2026-12-20 and adds to Q12.

1. **The working directory is inherited one way.** Item 6's sentence becomes: "inherited: every program gets its starter's current
   directory, after any `chdir`, as the working-directory record of its bundle: the directory's connection and its path". The startup
   message has no `.` entry. `PWD` is an ordinary environment variable that says the path, and carries nothing.

2. **It is an open directory, not a name.** The working directory is a thing the starter holds open and hands on, like a descriptor. It
   need not be reachable by name in the new program's namespace, and it gives the program that directory's subtree with the rights of
   the connection and nothing above it (`..` does not climb out of a directory handle, OS-ARCHITECTURE section 10).

3. **Its rights, and who pays.** A program the shell starts itself gets a fresh connection with the rights of S4-SPEC's amendment of
   2026-12-30 (fifth), opened from the program's own account, so what it makes there is charged to it. A program started by another
   program gets a duplicate of the starter's own connection: no more rights than the starter has, and charged where the starter's is.
   A program started with no bundle has no working directory, and a relative path fails with `ENOENT`.

4. **Q12.** "standard input, output and error" in Q12 are descriptors 0, 1 and 2 as the starter gave them. An open file or directory a
   program inherits may lie outside what its namespace can name: the starter, who could reach it, opened it and gave that one open thing
   (item 7 of the amendment of 2026-12-20). The namespace bounds what a program can open by name; it does not bound what it is handed.

---

**For the owner:** a program starts in the directory its starter was in at that moment, whoever the starter is, and `cat < secret` works
in a sandbox because the shell opened `secret` and handed over that one file.

---

## Draft 6. SHELL-SPEC: a redirection is the open file

**Today** (section 8, R1):

> **R1.** `>`, `>>`, `<`, `>[2=1]` and `>[2] f` work on any command, shell callees included.

---

### Amendment 2026-12-30 (second): what a redirection gives a program — **user-approved**

*(The approval paragraph is written when the owner approves.)*

R1 gains: "A redirection to or from a file gives a started program the open file itself, as its descriptor 0, 1 or 2 (S4-SPEC,
amendment of 2026-12-30 (seventh)): the file holds what the program has written while the program still runs, `>>` appends each write
at the end, and the program can ask the file's size and move in it. A shell callee's redirection reads and writes the same open file.
The shell opens the file before it starts the command; if it cannot, the command is not started."

---

**For the owner:** redirection in `ish` behaves as in any Unix shell, for every kind of command.

---

## The namespace assumptions these drafts rely on

Only two: OS-ARCHITECTURE section 10 (authority is the handles a program holds, whether or not they are in its table), and the owner's
statement of 2026-12-02 that a program's authority is its namespace plus what it inherited at creation. Draft 5, item 4 says the second
in the spec's words. Nothing here relies on a namespace per job, on `fork` copying one, or on narrowing at a spawn, and nothing here
would have to be taken back when those are built: a mount handed down by a starter would be one more kind of record beside the
working directory's.

## The decision row (in `docs/records/decisions.md` as OD498)

| OD498 | **One descriptor table for every program, handed over as the bundle; the stream roles, the tty markers and the shell's pump go** (owner, 2026-12-30: "Yes, adopt it"; design in `docs/records/design-draft-standard-streams.md`, spec text in `docs/records/spec-drafts-2026-12-30-streams.md`; extends OD428 to every program and replaces its "the roles stay, for programs without the C library"). Standard input, output and error are descriptors 0, 1 and 2 of the one table, whatever a program's language, and every starter, the shell included, writes a bundle. A shell redirection hands over the open file. The working directory travels only as the bundle's record. A program never starts with 0, 1 or 2 empty: its runtime puts a dead end there at start, which behaves as `/dev/null` and holds no handle (owner, the same day: "follow Fuchsia here and put in a 'dead end'"); a running program that closes one still gets that number from its next `open`. Native commands run on the C library's start until DL8 makes that every program's. Built as the epic `one-table`, before `dynlink`, so that `LIBOS_1` has no standard stream by role. No kernel ABI change. Rejected: keeping both with a translator (some intermediary would have to open bundles); `rt` reading the bundle with the roles kept (a second reader, and the pump stays); descriptor entries inside the startup message (OD428's reasons hold); one kernel stream object for pipes, files and the terminal (an ABI change that removes nothing above the kernel); leaving an ungiven 0 to 2 closed as Linux does (the next `open` becomes standard output). | Decided |
