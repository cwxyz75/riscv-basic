# Plan: the C library never aborts for want of memory (answers D43)

**Record of 2027-01-02.** The plan as a planning agent wrote it for the owner, who approved the full conversion ("no C call ends the
process because an allocation was refused") as an epic to go after `dynamic`. The work items are `work/LF0.md` to `work/LF8.md` (slices A
to H are LF1 to LF8); the four questions at its end are `work/Q-LF1.md` to `work/Q-LF4.md`, not answered when this was written. The
counts are from `origin/epic/dynamic` at `25f3253a8`; "my first report" and "you" are the planner's words to the owner. D43, which it
answers, was then on `epic/dynlink` and `epic/dynamic` only.

Read-only again: nothing changed, built or booted. All figures are from `origin/epic/dynamic` at `25f3253a8`. I read "infallible" as you did: no C call ends the process because an allocation was refused.

## Counts, rechecked

| Where | Unguarded allocating sites | Note |
|---|---|---|
| `libc/src` (43,211 lines) | 250 to 290 | regex plus "guard within 8 lines"; a few are pre-reserved further away |
| `cfmt` | 46 | all of printf, scanf, time, getopt text |
| `unixshim` | 23 | |
| `dns` | 17 | already has `failalloc` as a dev-dependency |
| `mapcore` | 16 | |
| `pathres` | 11 | plus 5 allocating clones |
| `pregex` | 8 | boxed syntax tree |
| `waitcore` | 5 | |
| `fdtable` | 4 | 6 already guarded |
| `fdbundle` | 1 | 12 already guarded |
| `resolve` | 0 | only declares `alloc` |
| **Ten crates** | **131** | my earlier "about 120" was low |

So the epic is about 400 sites. Two findings that were not in my first report change the shape of the work:

- **`falloc` has no shared pointer, by rule.** Its header says "There is no `FRc` or `FArc`… a type that is shared is restructured, not wrapped." libc has 22 `Arc::new` sites over 14 types (`Special`, `Ep`, `Set`, `SignalSet`, `Stream`, `Owner`, `File`, `UnixObj`, `SockObj`, `DeadEnd`…). It also uses `Weak` (14 uses, 10 `downgrade`), `into_raw`/`from_raw`, `ptr_eq` and `strong_count`. This is the main design question (Q1 below).
- **libc is user-target only**, so `failalloc` (a host `std` allocator) can sweep the ten pure crates but not libc itself. libc needs an in-QEMU sweep driven by a heap hook. `rt/src/heap.rs:288` already has FA13's `fault-alloc-refuse-every`, which refuses everything; the sweep needs "refuse from the Nth".

`FMap`/`FSet` already have `range`, `first_key_value`, `reserve` and `insert_reserved`, so the 32 `BTreeMap`/`BTreeSet` uses (`poll.rs` 19, `spawn.rs` 9, `bundle.rs` 4) have a direct replacement.

## The epic and its slices

Suggested epic name: `libc-falloc`. Ids are yours; I use A to H.

| Slice | Size | What | Depends on |
|---|---|---|---|
| A | S | The checks, written first: the QEMU sweep, the heap hook, the enforcement root with a not-yet list, the line 46 interim | — |
| B | M | The shared pointer (Q1), then the mechanical `Arc` swap across libc | A |
| C | M | `cfmt` without a heap, and its libc callers | A |
| D | M | The other nine crates, with host sweeps | A |
| E | M | Descriptors and files | B, D |
| F | M | Processes: spawn, fork, bundle, threads, signals. Fable review, own PR | B, D |
| G | M | poll, sockets, AF_UNIX | B, D |
| H | S | Closing: startup through `or_abort`, `extern crate alloc` deleted, lists emptied, D43 closed | all |

**Parallel plan (cap 3):**
- Wave 1: A, then B, C and D together. They touch disjoint crates; C and D each edit only their own call sites in libc.
- Wave 2: E, F and G together. B's second half swaps every `Arc` type in one mechanical PR first, so the three do not collide on the `Entry` enum in `fd.rs`.
- Wave 3: H alone.

That is eight slices in about six PRs (A alone; B; C and D bundled if they finish together; E and G bundled; F alone for its review; H).

### A. The checks (S)

Files: `rt/src/heap.rs`, `libc/src/testhooks.rs`, `libc/tests/c/oom.c` (new) with `oom.expected`, `init/src/bin/suite.rs`, `scripts/alloc_check.py`, `docs/reference/ALLOC-ALLOW.md`, `docs/reference/LIBOS-ABI.md`, `docs/reference/TEST-TOOLS.md`.

- **Heap hook.** A per-thread "refuse the Nth allocation from now and every one after" counter in the thread block, plus a process-wide mode. It is exported as a test hook at `LIBOS_PRIVATE` (Q2). It replaces `fault-alloc-refuse-every`, or sits beside it if netd's test must stay as it is.
- **The sweep, `ctest oom`.** A table of scenarios, one per C call or family. Each scenario runs in a forked child. For N = 1 upward (capped at 400):
  1. Arm at N, make the call, disarm.
  2. Accept success, or the call's own refusal (`NULL`/`-1` with `ENOMEM` or `EAGAIN`, `EAI_MEMORY`, `GLOB_NOSPACE`, `REG_ESPACE`).
  3. Make the call again unarmed: it must succeed, which shows the state was left intact.
  4. Stop at the first N where nothing was refused.
  A child that exits 101 fails the scenario; the parent prints the scenario, N and the child's `##TRACE` line, which names the site.
- **Fails first.** The first scenario is `snprintf`, which dies at N=1 today. Watch that with one `make kquick`. The suite case is `no_c_call_ends_the_program_for_want_of_memory`.
- **Not-yet list.** Scenarios not yet passing are listed in the test. A listed scenario that passes is a failure, so the list can only shrink. H asserts it is empty.

### B. The shared pointer (M)

Files: a new small crate (or a `falloc` module, per Q1), its tests, then every `Arc<` in `libc/src` and `unixshim/src`.

- `try_new -> Result<_, NoMemory>`, `clone`, `downgrade`/`upgrade`, `into_raw`/`from_raw`, `ptr_eq`, `strong_count`. Nothing else allocates.
- Acceptance, written first: a `failalloc` sweep (`try_new` refused at N=1 returns `NoMemory`, nothing leaks), a loom model of clone, drop and upgrade racing, and Miri over the unit tests. These are host tests, so they fail before the crate exists.
- Second PR: the mechanical swap of all 14 types, each `Arc::new` becoming a refusal with the call's errno. The sweep's `socket`, `open`, `epoll_create1` and `memfd_create` scenarios are the check.

### C. `cfmt` without a heap (M)

Files: `cfmt/src/printf.rs`, `scan.rs`, `time.rs`, `getopt.rs`, `getopt_long.rs`, `sigrt.rs`; `libc/src/stdio.rs`, `file.rs` (`vfprintf`, `scan_stream`), `compat.rs` (`vdprintf`, getopt messages, `asctime`), `posix2.rs` (`verror_at_line`), `stdlib.rs` (`__assert_fail`).

- `format` writes to a sink trait, not a `Vec`, and borrows `%s` arguments. Numbers go through a fixed stack buffer. `vsnprintf` writes straight into the caller's buffer; `vfprintf` into the stream; `vasprintf` counts, then `malloc`s once.
- Acceptance: a host test that runs the existing printf vectors under `failalloc` and asserts the allocation count is zero (fails today). The existing comparison against the host's libc stays green. The sweep's `snprintf`, `fprintf`, `dprintf`, `sscanf`, `strftime` and `getopt` scenarios leave the not-yet list.

### D. The other nine crates (M)

Files: `pathres`, `pregex`, `mapcore`, `fdtable`, `fdbundle`, `waitcore`, `dns`, `resolve`, `unixshim` (about 85 sites), and only the libc lines that call them (`fd.rs`, `compat.rs` for mmap and `regcomp`, `netdb.rs`, `unix.rs`).

- Each crate drops `extern crate alloc`, moves to `FVec`/`FBox`/`FMap`, and returns `NoMemory`.
- Acceptance: one `failalloc` `Runner` scenario per crate operation (parse a pattern, resolve a path, cut a mapping, duplicate a table, build a query). A leftover infallible allocation aborts the child, and the runner reports it. Each crate leaves the enforcement not-yet list in the PR that converts it.

### E. Descriptors and files (M)

Files: `libc/src/fd.rs`, `fdkinds.rs`, `file.rs`, `file/lock.rs`, `fd/locks.rs`, `compat.rs` (env, `opendir`, `realpath`, `msync`, `mprotect`), `glob.rs`, `search.rs`, `netdb.rs`, `stdlib.rs`, `posix2.rs`, `words.rs`, `native.rs`. About 90 sites.

- `open` stops copying the mount table on every call (`fd.rs:1064`, `1243`): the table becomes a shared snapshot swapped on mount and `chdir`.
- What libc hands to a C caller (`glob`'s vector, `getaddrinfo`'s list, `realpath`'s result) is `malloc`'s, so its free is plain `free`.
- Acceptance: the sweep's `open`, `fopen`, `opendir`, `getcwd`, `realpath`, `glob`, `regcomp`, `getaddrinfo`, `hcreate`, `tsearch`, `setenv`, `mmap`, `flock` and `fcntl` lock scenarios.

### F. Processes (M, Fable review)

Files: `libc/src/spawn.rs` (45 sites), `fork.rs`, `bundle.rs`, `unixrights.rs`, `unixrec.rs`, `thread.rs`, `sig.rs`, `ptimer.rs`, `psync.rs`. About 75 sites.

- The child table's room (the entry, its list links, the pid, group and koid sets) is reserved in `fork`/`posix_spawn` before the child exists. Noticing and reaping use `insert_reserved`.
- The hard case is a child this process did not start and first learns of while waiting (`listed_child`, `adopt_child`). `waitpid` has no `ENOMEM`. The slice must design this: probably leave the child unnoticed and look again on the next call. I did not resolve it.
- Acceptance: the sweep's `fork`, `posix_spawn`, `execve`, `popen`, `system`, `waitpid`, `pthread_create`, `sem_open`, `timer_create` and `signalfd` scenarios, plus one where a child ends while the parent's heap refuses everything and the parent still reaps it.
- `docs/reference/CONCURRENCY.md` applies: reservations move work under existing locks.

### G. poll, sockets, AF_UNIX (M)

Files: `libc/src/poll.rs` (45), `socket.rs` (13), `unix.rs` (35).

- `poll`/`select` reserve their scratch from `nfds` up front and refuse with the call's errno.
- `epoll_wait` has no memory error, so `epoll_ctl` reserves what reporting that registration will need.
- Acceptance: the sweep's `poll`, `select`, `epoll_ctl`, `epoll_wait`, `socket`, `bind`, `connect`, `accept4`, `socketpair`, `sendmsg` with rights and `recvmsg` scenarios.

### H. Closing (S)

Files: `libc/src/start.rs`, `libc/src/lib.rs`, `scripts/alloc_check.py`, `ALLOC-ALLOW.md`, `LIBOS-ABI.md`, `work/D43.md`.

- Startup (argv, env, mounts) goes through `or_abort`, counted in `ALLOC-ALLOW`'s table like a daemon's.
- `extern crate alloc` is deleted from libc; both not-yet lists are asserted empty and removed.
- Independent oracles: under a small memory quota, `lua` allocating until refusal prints its own "not enough memory" and exits 1; busybox prints its own "out of memory"; `sqlite3` returns `SQLITE_NOMEM` and keeps its session. Each is compared with the host's transcript. All three would die with exit 101 today if the refusal lands in printf.
- One process-wide "refuse everything" pass over a short program, to catch the signal thread and other threads the per-thread hook does not reach.

## How enforcement works

The same mechanism as OD422, so nothing new to trust:

- `scripts/alloc_check.py` gains a fourth root, `oslibc`, beside `daemons`, `dynload` and `rtcore`. Its closure is libc and the crates it links; `libm` needs a whitelist line.
- No file in the closure may contain `extern crate alloc` or an `alloc::` path. The script's regex already lets `core::alloc::Layout` and `falloc::` through. `stdlib.rs`'s `alloc::alloc::{alloc, dealloc, realloc}` has to call `rt`'s heap directly.
- Slice A adds a "C library: not yet" list to `ALLOC-ALLOW.md` naming `oslibc` and the ten crates. A listed crate that is clean fails, and an unlisted crate that links `alloc` fails. The self-test plants both faults.
- If Q1 goes my way, the shared-pointer crate becomes a second exempt crate beside `falloc`.
- The structure check proves nothing can abort in an allocating call. The sweep proves the refusals are handled and state is left intact. Both are needed.

## What waits for DL8, and what can start now

**Waits for the `dynamic` epic to reach `main`:** everything that edits `libc/src`. That epic changes 30 libc files (+1535/−206). `LIBOS_PRIVATE`, `rtcore`, the `os` crate, `LIBOS-ABI.md` and the extra `alloc_check.py` roots exist only there. DL8 is at its last part (8E), so the wait is short.

**Can start now, from `main`:** B's first PR (a new crate, no conflicts), and the host halves of C and D. The ten crates differ between `main` and `epic/dynamic` only in `cfmt/src/sigrt.rs`.

My recommendation is to start only B's crate now and cut the epic when `dynamic` merges. Starting C and D early saves perhaps a day and buys merge work in `compat.rs` and `fd.rs`.

## Sizes

About 400 sites, eight slices, roughly +9k/−5k lines. That is about a third of the falloc epic (20 PRs, +40k/−20k, twelve days). With three engineers I would expect four to six days. Code size: a few KB on `libos.so`, not measured.

## Risks

- **The shared pointer is new unsafe code** under every descriptor. Mitigated by loom, Miri and the sweep, and by keeping it about 300 lines.
- **Error paths nobody runs.** The sweep runs each one, but only for calls with a scenario. A call with no scenario is covered by the structure check alone.
- **Reservation under locks** (F and G) can lengthen holds. The owner-approved lock census applies only to kernel locks; these are library locks, so say so in the PRs.
- **The late-noticed child** in F is undesigned.
- **Sweep time in QEMU.** About 60 scenarios, each a handful of forks per N, with N usually under 30. Keep it in the suite with a cap and a deadline.
- **Heap hook on the fast path.** One thread-block word read per allocation. Measure with `ctest malloc` before and after; if it shows, use a feature build (Q2).

## LIBOS-ABI line 46, interim

Line 46 says "A failure to allocate is an answer (`NULL`, `ENOMEM`), never an abort." Until H, reword it to what is true: `malloc` and its family always answer; other calls may still end the program with exit 101, with the list kept in `ALLOC-ALLOW.md`. H restores the sentence and adds its "held by" line (the `oslibc` root and `ctest oom`). It is a reference document, so it changes in place, in slice A. Nothing under `docs/specs/` is touched; I did not check S7-SPEC for a matching sentence, so someone should before H.

## The `os` crate before the freeze

Nothing is required. Every call that can allocate already returns `Result<T, Error>` with an `ENOMEM` path (`os/src/sys.rs:33-60`, `net.rs:109`) and uses `FVec`. The calls without a `Result` (`sleep_ms`, `millis`, `stdin`/`stdout`/`stderr`, `Args::get`, `exit`) do not allocate.

One recommended change: `Dir::next_entry` returns `Option<DirEntry>` (`sys.rs:356`). That is fine while `opendir` reads the whole directory at open, but it can never report an error if reading later becomes incremental. Make it `Result<Option<DirEntry>>` before `LIBOS_1` is released; it is one signature.

The C ABI needs nothing: abort becoming `ENOMEM` is compatible.

## Questions for the owner

**Q1. May libc have a fallible shared pointer?** falloc's rule says shared types are restructured, not wrapped.
- I recommend yes, as a separate small crate with its own OD entry, exempt in `alloc_check.py` like `falloc`.
- Descriptor objects here are userspace objects shared between threads and between `dup`'d slots. Reference counting is their real model, not a convenience.
- The alternative is slot tables with hand-kept counts across 14 types, which is more code and more ways to get a count wrong.
- `falloc` itself stays `forbid(unsafe_code)`.

**Q2. Is the heap hook shipped in `libos.so` at `LIBOS_PRIVATE`, or only in a feature build?**
- I recommend shipped, matching the dynlink plan's Q4 (tests run against the shipped library). A program can only refuse its own allocations with it.
- Fall back to a feature build if the malloc benchmark moves.

**Q3. May C library startup abort?**
- I recommend yes, through `or_abort`, counted. It matches OD422 (5) and the Windows CRT.
- The alternative is the loader-style exit 127 with a message, which is more work for no caller that can react.

**Q4. Does this epic run before the freeze?**
- I recommend yes for A to H, or at minimum A (so line 46 is true when released) and the `next_entry` signature.
- The rest is ABI-compatible and could follow.

## Not verified

- The counts are regex-based (±15% for libc).
- I did not build a call graph, so a scenario list written from the site list may miss calls reached indirectly. The closing process-wide pass is there for that.
- I did not check for uses of `Arc` through type aliases.
- I did not read S7-SPEC.

The planner's per-site scratch lists were not committed; each slice recounts its own sites.

## Appended 2027-01-02: the owner's answers to Q2 and Q4, and a further request

- **Q4:** "This runs before the freeze." All of A to H (OD522).
- **Q2:** "Test build only. Don't like the risk of having a secret symbol." (OD523). This replaces the recommendation above and slice A's "exported at `LIBOS_PRIVATE`": the hook is compiled only into a test build of `libos.so`, the sweep runs against that build as a program of its own, and the build checks prove the hook absent from the shipped library. The fast-path risk is gone with it. LF1 says what is built.
- **Further:** the owner asked for the same for every hidden symbol `libos` already has (OD524, LF9, after E to G and before H). Later the same day: only those whose purpose is strictly testing move; LF9 classifies them first.
- **Q1 and Q3:** "The c library may have a reference counted shared pointer and may abort during startup." (OD525, OD526). No question is open.
