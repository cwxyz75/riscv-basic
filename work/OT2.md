---
id: OT2
kind: slice
title: "Native commands run on the C library's start and use descriptors 0 to 2: a native program started by a C program gets its redirections, its descriptors and its starter's directory"
area: libc
horizon: long
complexity: M
change_risk: M
epic: one-table
blocked_by: [OT1]
refs: [OT0, DL6, DL8, OD439, OD495, T18, USER-VIEW-SPEC, S4-SPEC]
---

**Acceptance, written first** (the reported defect; the first five fail today).
- From BusyBox `sh`: `/bin/ls > f; echo $?; cat f` prints 0 and the listing (today: an empty file and 141).
- `echo hello > f; /bin/cat < f` prints `hello` (today: nothing).
- `/bin/echo x > /dev/null; echo $?` prints 0; `/bin/cat < /dev/null` prints nothing and exits 0.
- `cd /tmp; /bin/ls` lists `/tmp`, not the directory BusyBox was started in (today: the starting directory).
- **T18's last item (OD495; S4-SPEC amendment 2026-12-30 (fifth); USER-VIEW-SPEC amendment 2026-12-30 (fourth) items 1 and 3): a native
  program that a C program starts after `chdir` gets the starter's directory, not the one the starter was started in.** OT2 closes T18.
  In the shell test, each with a native program (`probe` writes `./f`, or one that lists or creates by a relative name):
  - a BusyBox `sh` script does `cd` into a subdirectory of a directory made under `/tmp` and starts it: what it makes is in the
    subdirectory, and it reads the files there;
  - a C program's `fork` child does the same after its own `chdir`, and so does a program it `exec`s after `chdir`;
  - a program whose starter's directory is read-only gets no more: after `chdir` to a read-only place (`/home`) and under
    `confine { ".": "r" }`, the native program may not make a file there, the start directory being writable or not;
  - the program started holds nothing of the directory its starter was started in that its starter does not hand it.
- A native command given descriptor 3 by `posix_spawn` (`adddup2`) can write to it.
- `/bin/echo x | /bin/cat`, and `/bin/ls >> f` twice (the file holds both listings: the append is the stream's).
- A native command whose reader has gone ends as a C program does (status 141 at the shell), and the existing pipeline tests stay green.

**The change.**
1. The ordinary native commands in `init/src/bin/` (`ls`, `cat`, `echo`, `ps`, `free`, `fetch`, `ping`, `netinfo`, `nproc`, `basic`,
   `httpd`, `udpecho`, `hello`, `spin`) start through `oslibc::run_main()` as the C ports do (`init/src/bin/gzip.rs`), with a Rust `main`,
   and read and write descriptors 0, 1 and 2 and resolve paths through the library's table and working directory. This is where DL8 takes
   every program; nothing here is redone then.
2. `init/src/prog.rs` keeps its helpers (arguments, `complain`, reading a file) over the library's calls, and loses `stdin`, `stdout`,
   `base_for` and `EXIT_PIPE`.
3. **Check each of `probe`, `bomb`, `hog`, `ipchog`, `forkbomb` and `crash`** before moving it: they exist to hit a limit or a fault. One
   that still hits what it is a test of moves like the rest. One that does not keeps `rt`'s start and calls the library only to set up
   and use its descriptor table; say which in the PR, with the reason. None keeps reading a stream role.
4. Measure and record in the PR: the size of `echo` and `cat` before and after, and the time from start to `main` (one `make kquick`).
   Expected from reading: at most about 200 KB more each while programs are static; one call more to the process server at start.

**Deletes.** Native programs' reading of `Role::Stdin` and `Role::Stdout`; the exit-141 convention of `rt` programs (S4-SPEC section 8).

**Not here.** The shell, `init`, the daemons and the test harness stay on `rt`: they have no inherited descriptors.
