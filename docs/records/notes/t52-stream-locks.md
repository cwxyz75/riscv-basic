# T52: stream locks for stdio

The plan and its revision, joined (read at `main` b7019312a). `work/T52.md` has what is left.

## 0. Where the brief is wrong, and what the code already does wrong

- **fork with another thread half way cannot happen.** `fork` answers ENOSYS when a second thread exists (`libc/src/fork.rs:265`, again at `:281`). The only half-way state a child can copy is the forking thread's own, when `fork` is called from a handler that interrupted its own blocked stream call.
- **`PiLock` is not usable as is.** `PiLock::lock` calls `sync::taken()` (`thread.rs:929`), which is exactly the `held` count to avoid; it is also `'static`-only and not recursive. Use the `Mutex_` machinery under it.
- **`quick_exit` does not exist** in libc. `_exit` (`compat.rs:1617`), `_Exit` and `abort` (`stdlib.rs:363`, `:369`) flush nothing and need no change.
- **No wide-character stream calls exist** (no `fputwc`, `fgetwc`, `fwide`). Nothing to do.
- **Open POSIX has no stdio or `flockfile` cases** (`third_party/fetched/posixtest/.../conformance/interfaces` has none). The oracle that fits is the C transcript against a Linux host.
- **Nothing flushes stdout before a read of stdin** (`file.rs:246-279` touches no other stream). No lock-order problem today, but see decision D4.
- **The single-threaded case was broken at the place this work defines** (fixed by the first step). A handler runs inside a blocked `fd::write` or `fd::read` whenever `held == 0` (`sig.rs:529-544`, `deliver_pass` `sig.rs:1648`). `File::flush` keeps its progress in a local (`file.rs:81`); a handler that writes the same stream re-flushes the whole buffer and the outer loop then zeroes `wlen` (`file.rs:98`), so bytes are duplicated and lost. A handler `fclose` frees `buf` under the in-flight write (`file.rs:517`).
- **`ungetc`, `feof`, `ferror`, `clearerr`, `fileno`** (`file.rs:622-710`) are neither entries nor under `unseen`.
- **Spec tension (not edited).** USER-VIEW-SPEC line 579 says a signal is held to the way out of any entry "that takes a lock". Read literally, a stream call blocked on a pipe would never run handlers, which is the deviation the owner asked to fix. The plan treats the stream lock as not such a lock. The owner may want a one-line clarifying amendment; record it in `work/`.

## 1. Kind of lock

**One recursive, owner-tracked, priority-inheritance, robust lock per `FILE`, built from `Mutex_`** (`thread.rs:578`, 24 bytes, kind `K_PI | K_ROBUST | recursive`). Add a `StreamLock` type beside `PiLock` (`thread.rs:911`) with a `const fn new` for the static streams (`file.rs:286`).

- **PI:** CONCURRENCY rule 3 requires it for a wait on one known thread. The uncontended path is still one user-mode CAS (`thread.rs:964`).
- **Robust:** a thread that ends owning a stream by `flockfile` leaves a dead tid in the word. The kernel answers BAD_STATE and poisons it (SYSCALLS.md `futex_lock_pi`), and `pi_lock` already takes over (`thread.rs:994-1004`). The wrapper clears `K_INCONSISTENT` and goes on; the stream is consistent because library holds are released at thread end (section 3). No per-thread list of locked files is needed.
- **Not counted in `SignalState::held`**; it never calls `sync::taken()`.
- **Every transition happens inside `sig::enter()` or `sig::unseen`.** Otherwise the signal thread can stop a thread between the word's CAS and `owner`/`count` (`thread.rs:1039-1040`), and a handler's stream call then gets EDEADLK from its own half-taken lock. So `flockfile`, `ftrylockfile` and `funlockfile` are entries. Test recursion against the word (`state & OWNER_MASK == tid`), not the `owner` field.
- **`*_unlocked` become truly unlocked.** `compat.rs:33-66` forwards to the locking names today; point them at the unlocked internals. Add `flockfile`/`ftrylockfile`/`funlockfile` to `libc/include/stdio.h`.
- **Space:** `FILE` is opaque (`stdio.h:6`) and the std streams are pointers (`file.rs:296-300`), so growing `File` is no ABI change.
- **What the lock protects (rule 6):** every `File` field except `prev`/`next` and a new pin count (both `OPEN`'s) and a new atomic `io` byte (written by the owner, read by anyone).
- **Order:** a stream lock is outermost. Nothing may wait for one while holding a `sync::Mutex`; add `debug_assert!(held == 0)` on the wait path. `OPEN` may be taken under a stream lock, never the reverse.
- **A refused lock** (`pi_lock` answers 12 for the word's page, `thread.rs:1024-1025`; EINVAL for BAD_STATE without owner-died, which is a wait cycle or a chain deeper than 8, `thread.rs:1017`):
  - a call that can report fails without touching the stream (ENOMEM or EDEADLK);
  - `flockfile` (void) ends the process with a named `##ABORT` line, as `pthread_join` and `pi_release` do (`thread.rs:396`, `:1064`);
  - the exit walk skips the stream; `clearerr`, `setbuf` and `perror` do nothing; `rewind` sets `errno`.

## 2. Signals

**A stream never calls the blocking `write` or `read`. It calls a step that makes at most one transfer and runs no handler between a transfer that moved bytes and its return. The stream records the count in the `FILE` at once. Waiting is a separate step, and after any wait the stream reads its own state again.**

- **Two descriptor-layer primitives**, internal:
  - write once or read once: never waits; answers a count, "would wait", or an error;
  - wait until writable or readable: handlers run here.
- A kernel-stream step that answers "interrupted" runs the handlers and answers "look again"; it does not repeat the call with old pointers.
- A step that may deliver a signal with nothing moved counts as a wait. Two cases: SIGPIPE (`sig.rs:2610`) and the terminal's background check (`jobctl::check`).
- **At every point where a handler can run, nothing in flight refers to the buffer and the `FILE` is exact.** So:
  - A jump, `pthread_exit` or `exit` from a handler leaves exactly the unwritten bytes. Each is written once later.
  - A handler may use the stream fully: write, flush, seek, even close. The outer call finds what the handler left, and sees a close by fix/fflush-all's `seq`.
  - A handler's bytes land after what was already buffered, in order.
- `lseek`, `close` and `open` inside a stream call stay under `sync::taken()` (`close` is made last, with the record already closed).
- The `io` byte stays only as the hint "owner is waiting for input", for the exit walk.

**Each way out of the wait:**
- *siglongjmp, `pthread_exit`, `exit` from a handler:* exact, as above.
- *Cancellation:* returns through the frames, exact.
- *fork from a handler:* parent and child each hold a copy of the unwritten bytes, and each writes it. This is POSIX's ordinary fork behaviour; no byte already written is repeated.
- *exec from a handler:* the unwritten bytes are dropped, as any exec does.

**What glibc does** (`libio/fileops.c`):

- `new_do_write` calls `_IO_SYSWRITE` and resets the buffer pointers after it returns.
- `_IO_new_file_write` loops over `write` with the progress in locals (`to_do`, `data`).
- No signal is masked around either.

So a handler that jumps out between the write and the pointer update, or after a partial write, leaves written bytes in the buffer, and glibc writes them again. The revised rule is stricter than glibc.

**Hold records (with the lock).** Each library hold is a stack record `{file, set_io, took_lock}` (`set_io`: only the hint that the owner waits for input) chained from a new word in `SignalState` (`rt/src/tls.rs:64`), with a count.
   - `__os_setjmp_mark` saves the count in the spare bits 8-31 of `PARKED_WORD` (`sig.rs:391`; `nparked` is at most 4, so mask the read at `sig.rs:435`).
   - `__os_longjmp_mark` (`sig.rs:408`) pops records above the saved count: clears `io` if the record set it, drops one recursion level, releases at zero.
   - After `siglongjmp` out of a blocked stream call the stream is free and keeps what was not written. `flockfile` holds are not records and survive a jump.
**The cases:**
   - *Handler while its thread waits for a lock another thread holds:* the outer kernel wait has ended with INTERRUPTED; the handler's own lock call queues, gets the lock, releases; the outer loop waits again. No self-deadlock.
   - *Handler uses the stream its thread owns:* recursion, over a record that is exact.
   - *Handler uses another stream, two threads crosswise:* a true cycle. The kernel refuses it (BAD_STATE, "waiting would close a cycle"), so one handler's call fails with EDEADLK instead of hanging.
   - *glibc and musl:* both let the owner re-enter with the buffer in whatever state it is in. musl's `__lockfile` returns 0 when the caller's tid already owns the word (read today, kraj/musl mirror, about 1.2.5). After a jump out, both leave the stream owned by that thread for good and other threads block forever (musl from that source; glibc from memory).

## 3. Cancellation, pthread_exit, thread death

- **Deferred:** a stream call is a point through `fd::write`/`fd::read` (`fd.rs:1404`, `:1493`) and acts in `leaving()` → `settle()` (`sig.rs:311`). Declare `_entry` first and the lock guard second in every function, so the guard drops first and `cancel::outside()` (`cancel.rs:95`) holds with the lock released. No change to `cancel.rs`.
- **Waiting for a stream lock is not a point**, as for a mutex; the poke is cleared by `sig::deliver()` and the wait goes on.
- **Asynchronous:** the byte path is under `unseen` (`sig.rs:348`). The kernel hand-over on a contended unlock runs inside `sig::enter()`, so there is no window at depth 0 with the lock held.
- **`pthread_exit`** (`thread.rs:447`) pops all hold records before `run_cleanups()`; `exit` (`stdlib.rs:355`) pops them before `run_atexit()`. A cancellation never acts inside a handler over a call's frames (`cancel.rs:58`).
- **`flockfile` held at thread end:** the next locker takes the stream over (robust). glibc and musl block forever; musl stores 0x40000000 on purpose (`ftrylockfile.c`, read today). POSIX is silent.

## 4. fork, vfork, exec

- **fork child** (`os_fork_child_main`, `fork.rs:694`): for the three static streams and each in `OPEN`, a nonzero lock word is rewritten to the child's tid (word and `owner`), count kept. Reset the threaded flag (section 6) to false. Buffers are the usual copy; double output of unflushed data is POSIX's.
- **vfork:** the child runs on the parent's thread, so recursion just works. Open point: a child that leaves by `_exit` from a handler abandons frames, and `vfork_child_exit` (`compat.rs:1619`) must pop hold records to the count at `vfork`. I did not read that path.
- **`release_for_exec`** (`file.rs:347`): no change, no locks. It runs only single-threaded (`fd.rs:2083`) and never returns to the abandoned frames. Update its comment.

## 5. exit, fflush(NULL), fclose, freopen

**What others do:**
- **glibc 2.38 and later:** `_IO_cleanup` calls `_IO_flush_all` and `_IO_unbuffer_all`; each holds `list_all_lock` and takes a blocking `_IO_flockfile` on every stream (`libio/genops.c`, master, read today; NEWS 2.38 resolves bugs 14697 and 15142). So `exit` blocks while another thread holds a stream. Before 2.38 it flushed without locks (from memory).
- **musl:** `__stdio_exit` → `close_file` → `FFINALLOCK`, blocking. `fflush(NULL)` holds the list lock across the walk and each blocking write, which is the shape of our current bug.
- **POSIX 2024:** `exit` "shall then flush all open streams with unwritten buffered data". `flockfile` APPLICATION USAGE: "A call to exit() can block until locked streams are unlocked". RATIONALE: "If two threads each hold the lock on the other's FILE, deadlock ensues."

**Recommendation for the walk** (`flush_all`, `file.rs:328`): for each stream, try the lock.
- Busy and `io == reading`: skip. An owner reaches a blocking read only with its write buffer empty (`file.rs:257`), so there is nothing to flush. This removes the common hang: a thread in `fgets(stdin)` while `main` returns.
- Otherwise wait for the lock. An owner blocked in a write, or a `flockfile` holder, makes `exit` wait, as on glibc and musl. See D1.

**The walk against fclose:** `OPEN` is never held while waiting for a stream. A `FILE` record is never given back to the heap, and each opening has a number (`seq`): the walker holds a record and its number, takes the stream's lock, and looks at the number again. `fclose` from a handler while frames below still hold the stream's lock must not put the record on the free list until the last unlock, or a new `fopen` would overwrite a held lock.

**fclose or freopen against a concurrent user:** they take the lock, so they wait for the user's call to end. A third thread still queued on a freed `FILE` is the program's bug, as on glibc.

## 6. Cost and the switch to a second thread

- **Slow path (anything that is an entry today): always lock**, single-threaded too. One CAS pair beside `sig::enter()`.
- **Byte path** (`get_byte`/`put_byte`, `file.rs:580`, `:593`): one sticky `static THREADED: AtomicBool` beside `OTHER_THREADS` (`thread.rs:28`).
  - False: exactly today's `unseen(take_buffered)` plus one load and branch.
  - True: inside the same `unseen`, CAS-lock (or see the caller already owns it), move the byte, CAS-unlock. A failed lock CAS, or a failed unlock CAS (waiters), falls to the slow path in an entry.
- **Why the switch is safe:**
  - The flag is set on the program's only thread before a second can exist: in `pthread_create` before `thread_spawn` (`thread.rs:289`), and where `ptimer` starts its notifier (the notifier later calls `pthread_create` asynchronously, `ptimer.rs:324`, `:350`).
  - That thread is then either between stream calls, or in a slow-path call that holds the lock. A handler cannot run inside `unseen`.
  - So no unlocked operation is ever in progress when a second thread starts.
  - Add a debug assertion in `pthread_create` that a library thread (`SignalState::library`) finds the flag already set.
- **Measure** as OD490 did: `libc/tests/c/stdiocost.c` for the unlocked names (must not move) and a new mode for `getc`/`putc` with the flag set. Record the figures in a new OD entry.

## 7. Calls that touch more than one thing

- **No call holds two stream locks.** `error`/`verror` (`posix2.rs:167-212`) flush stdout, then write stderr, in sequence.
- **Make atomic under one hold:** `puts` (`file.rs:667`, two `put`s), `perror` (`:822`, four writes), `fread` (`:556`), `fgets` (`:632`), `getline` (`compat.rs:2030`), `scan_stream` (`file.rs:168`), `error`'s stderr part.
- **`vfprintf`** (`file.rs:834`): render outside the lock (it allocates and reads `%s` memory), one `put` inside.
- **`__assert_fail`** (`stdlib.rs:405`): try the stderr lock; if busy, write descriptor 2 directly, so an assertion never waits.
- **`popen`/`pclose`** (`spawn.rs:2647`, `:2698`): one stream; read `popen_pid` under the lock.

## 8. Tests, written first

1. **Host, pure** (`stdiocore`): the buffer's loops behind a descriptor trait, a fake descriptor scripted with "moved k", "would wait" and "interrupted", and at every wait a handler action (nothing, write, flush, read, close, jump). After every script: the bytes delivered and the bytes still in the buffer are the bytes accepted, each once and in order. Planted fault: record the count after the wait instead of before. Not covered: real signals, the kernel lock.
2. **Shuttle:** that state machine with a model lock; N threads `fputs` whole lines to one stream while one runs the walk and one opens and closes streams. Checks: no torn line, no use of a freed stream, the walk ends. Not covered: PI, owner death, cancellation.
3. **C transcript, Linux host as oracle** (new `libc/tests/c/stdiolock.c`):
   - 8 threads × 10,000 `fprintf` lines, none torn;
   - a `flockfile` region with `putc_unlocked` is never interleaved;
   - `ftrylockfile` busy and recursive counts;
   - `fgets(stdin)` in one thread while `main` returns: the process ends. A current-glibc host may hang here, so this may have to be OS-only (not run).
4. **OS-only checks in the same file** (`#ifndef STANDALONE`), for what glibc leaves undefined:
   - a handler writes and flushes the stream its thread is blocked flushing, then everything arrives once;
   - a handler `fclose`s that stream: the outer call fails with EBADF;
   - `siglongjmp` out, then another thread can use the stream;
   - a thread exits holding `flockfile` and another gets the lock;
   - the crosswise handler case ends with EDEADLK;
   - cancel a thread blocked in `fwrite`, then the stream is usable;
   - fork from a handler inside a blocked `fwrite`.
5. **Also:** a file at a slow pager (a write and a read that move in part, then wait, jumped out of; every byte carries its index), and a reader that takes a few bytes at a time.
6. **Mutation checks:** remove the lock from `put`; remove the hold pop in `__os_longjmp_mark`. Each must fail a test above.
7. **Cost:** `stdiocost`, both modes.

Loom adds nothing: the flag switch is a sequential argument, and the lock is the kernel's.

## 9. Pull requests

- **PR A: the stream at a wait** (the write-once and read-once primitives, waiting apart; the loops re-read the `FILE`; the walk writes in place; `stdiocore` and its host tests). No lock: fixes the single-threaded corruption of section 0; two **threads** flushing one stream can still write twice.
- **PR B: the lock** (`StreamLock`, lock in every entry, `flockfile` family, unlocked names, `THREADED` and the byte path, fork child, the walk's lock and skip, hold records, atomic `puts`/`perror`/etc., header, shuttle and C tests, stdout flushed before a terminal read of stdin, cost figures). The epic does not go to main without it.
- **PR C: T52 leftovers** (below). May ride in B.

## T52, statement by statement

**Out of date:**
- "`pthread_key` destructors never run": they run (`thread.rs:131`, `:1576`).
- "no `pthread_cancel`": `cancel.rs:210`.
- no "barrier, read-write lock": `psync.rs:166`, `:279`, `:360`. The T151 note saying the same is also stale.
- "`nanosleep` does not validate": `thread.rs:1779`.
- "`pthread_attr_setstacksize` up to 64 MiB": no bound in the code (`thread.rs:556`).

**Still true:**
- no stream lock (this work);
- no `pthread_attr_setstack`;
- 256 KiB default stack (`thread.rs:26`);
- `pthread_exit` from main ends the process (`thread.rs:453`);
- a deleted and re-created key keeps stale values in other threads (`thread.rs:1632`); POSIX requires NULL in all threads;
- `rand` and `strtok` state are plain `static mut` (`stdlib.rs:306`, `string.rs:268`).
- The 128-thread limit is still referenced (`fd.rs:1005`); I did not check the launcher.

**Small enough to do with this (PR C):**
- `RAND_STATE` and `STRTOK_SAVE` as atomics (removes the data race, about 10 lines);
- a per-key generation so a re-created key reads NULL everywhere (about 40 lines).

**Not with this:** main-thread `pthread_exit` and `pthread_attr_setstack`. Each changes thread start or end.

## Interleavings tried

With the revised rule:

1. File stream: a short first step, a signal in the second, jump, later flush. Exact.
2. The same with return instead of jump, where the handler flushed the stream. The outer call finds it empty; no repeat.
3. The handler fills the buffer and flushes inside the outer flush's wait. Nested wait, in order, outer finds what is left.
4. The handler closes the stream in the wait. The outer call sees `seq` changed and fails with EBADF; the record is not freed.
5. Reader on a file stream: short read, signal, jump. The bytes are in the buffer and counted; the next `getc` returns them.
6. The handler reads the stream during the outer refill's wait. The outer call finds bytes in the buffer and takes those; it does not read over them.
7. SIGPIPE's handler jumps. Nothing moved in that step.
8. `exit` from the handler in the wait. The walk writes the exact remainder.
9. fork from the handler: as above.
10. Unbuffered `fputs(stderr)` of a long string, jump after part. The part is written once and the caller cannot know how much (see below).

With the lock:

1. A timer's notifier creates a thread while main is mid `getc` with no lock. This broke the first draft (flag set in `pthread_create` only); fixed by setting it when the notifier is made.
2. A handler inside a blocked `fwrite` calls `pthread_create`, and the new thread uses the stream. It waits; the slow path always locks.
4. A handler interrupts `flockfile` between the CAS and the owner store. EDEADLK on its own lock, hence the entry rule.
7. T1 in `fgets(stdin)`, T2 calls `exit`. Skipped, no hang.
8. T1 blocked writing a full pipe, T2 calls `exit`. Waits (D1).
10. `fclose` while the walker waits on that stream. Pin, dead mark, deferred free.
11. Two handlers on two threads, each writing the other's blocked stream. The kernel refuses the cycle.
12. Deferred cancel in a blocked `fwrite`. The guard drops before the entry; the thread acts with the lock free.
13. Asynchronous cancel between byte and unlock. Closed by `unseen` and the entry round the hand-over.
14. A thread dies holding `flockfile`, with and without waiters queued. Takeover in both.
15. fork from a handler inside a blocked write. The child rewrites the owner; its frames resume.


## What is left

- **Bytes in the caller's own array, in a call the program jumps out of.**
  - After a jump out of `fwrite` or an unbuffered `fputs`, the program cannot learn how much was taken.
  - After a jump out of `fgets` or `fread`, the bytes already put in its array were consumed.
  - The library writes nothing twice and drops nothing it holds. This is inherent to abandoning a call, and is the same for a raw `write(2)`.
- **A file with no kernel stream** holds handlers off for the length of its server call, as today.
  - Bounded by the server answering; CONCURRENCY rule 4 says it never waits for room.
  - I did not determine which servers give no stream.
- **Not traced:**
  - the TCP and Unix-socket send loops and the terminal read, in full;
  - whether a non-blocking try on each kind is as cheap as today's path for the common full-buffer flush to a file.

## The owner's decisions

Approved ("Yes, build it"). The decision entry is OD503.

- One recursive lock per `FILE` (CONCURRENCY rule 5).
- At `exit` and `fflush(NULL)` a stream whose owner only waits for input is skipped; otherwise the walk waits.
- A handler may use its thread's stream fully.
- A thread that ends holding `flockfile` passes the stream to the next locker.
- A refused `flockfile` ends the process with a named line.
- stdout is flushed before a terminal read of stdin.
- Files with no kernel stream keep handlers off during their bounded server call.

The sentence of USER-VIEW-SPEC line 579 (section 0) is left as it is; a clarifying amendment is the owner's to choose.

## Correction (2026-12-31, as built)

The plan's "`__os_setjmp_mark` saves the count in the spare bits 8-31 of `PARKED_WORD`" is out of date and was not built. #1683
uses bits 16-25 of that word for `handler_base`, and no count is needed: each hold record carries the handler level
(`sig::level`: signal-thread frames plus handlers the thread runs itself) at which it was taken, and `file::leave_holds(level)`
gives up every hold at that level or deeper. `siglongjmp` passes the destination's level, a handler's changed `pc` the left
call's, `pthread_exit` and `exit` pass 0. `jmp_buf`'s layout is untouched, and there is no `nholds`.

## Addendum, 2026-12-31: the walk and a holder that starts to wait (OD508)

The walk as first built skipped a stream only if its holder was already waiting for input when the walk looked; a holder that began
to wait afterwards, or that held the stream by `flockfile`, left `exit` waiting for the input. Now the walk queues (`lock.rs`,
`queue_for`) and the holder wakes it (`tell`). Each side stores and then loads, both `SeqCst`: the walk links itself and then reads
the mark, the holder sets the mark and then reads the count of walks. The mark is a record on the hold chain, so that a jump,
`pthread_exit` and `exit` take it back.

A review of the whole lock with fresh context (Fable, 2026-12-31) found no high fault and five small ones, four fixed: an
`*_unlocked` write by a handler over its thread's input wait now takes a record of its own, so it is written out and the mark
comes back; a wait for a stream that the thread's own handler took meanwhile counts one take more instead of `EDEADLK`; the end
of a nested input wait that marks the stream again tells the walks, `funlockfile` writes before it stops counting, and a
`flockfile` given back by a later handler leaves the wait around it owed its mark; `materialize` waits for the lock, so one left
by a dead owner is taken. The fifth stays: a walk on a thread for which no kernel handle can be made skips a busy stream, as
OD506's refused walk does.

`stdiocore/tests/walk_shuttle.rs` is a pure copy of the protocol under shuttle: it checks that the walk ends though the input
never comes and that nothing is written to a marked stream, and fails unless it catches each fault it plants. It is a copy, so a
change to `lock.rs`'s protocol is made in both.

The Opus look at those fixes found two medium faults in them, both fixed and both planted in the model: a nested input wait that
ended with output buffered left the wait around it unmarked (it is written out first now), and a write-out wrote only what was
there when it looked, so what a handler added meanwhile sat in a marked stream (`stdiocore::drain` writes that too). Left, and
harmless: a balanced `flockfile` pair under a call that lifted the mark can give an earlier take's count back early, so the
stream is marked while `flockfile` holds it, its holder only waiting; and a `siglongjmp` out of the write `funlockfile` makes
leaves the take held, to be given back by another `funlockfile`.

