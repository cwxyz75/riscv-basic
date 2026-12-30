# Spec amendments of 2026-12-30, as drafted and approved: wall-clock timers in the kernel (D41), and wording that no longer matches the `signals` epic

**Approved by the owner, 2026-12-30** ("The other spec drafts are all approved."), as reported by the coordinating session, with the recommended answers to questions 1 to 5
below (option A in draft 8). One sentence was dropped from draft 9 at the owner's word (question 6). "Other" sets apart the texts on standard streams, which are not here. Each amendment goes to the end of its spec, word for word, with an approval paragraph
(OD494 to OD496). Specs and code were read on `origin/epic/signals` (8ac666e93). Nothing was run.

In each draft, a block quote under "Today" is the spec's own sentence, and the text between the lines is the proposed amendment.

| # | Spec | Draft |
|---|---|---|
| 1 | KERNEL-V1-SPEC | The kernel turns wall-clock timers: a clock object, and timers armed on it |
| 2 | FS-SPEC | `clockd` tells the kernel's clock object of each step; the library no longer turns timers |
| 3 | S4-SPEC | The role `ClockStep` names the clock object |
| 4 | S4-SPEC, USER-VIEW-SPEC | `pidd` keeps the foreground group and writes the terminal's page; `consoled` only reports keys |
| 5 | S4-SPEC | What `ipchog` prints and what is compared |
| 6 | USER-VIEW-SPEC | The kernel-memory part of a quota |
| 7 | SHELL-SPEC | `jobs` and the jobs `spawn` makes |
| 8 | SHELL-SPEC | How a script continues a stopped job (options; needs an answer) |
| 9 | S4-SPEC, USER-VIEW-SPEC | A program may write where it can see |

## Questions for the owner

1. **One clock for each session, or one for the machine (draft 1)?** Linux has one. Here every session already has its own `clockd`, page and
   step event (`daemons/src/session.rs:589-612`, `:898-930`), and setting the clock in one session does not change another. *Recommended:* one
   clock object for each session, which keeps that.
2. **When a timer's setting itself meets an untold step, answer `ECANCELED` as Linux does (draft 1, item 5)?** Linux arms the timer and still
   answers `ECANCELED`. *Recommended:* yes; programs that use the flag are written for it.
3. **When a step cancels a timer that had also expired, is the expiry told (draft 1, item 5)?** Linux, from memory, drops it. *Recommended:* the first read
   says cancelled and the next gives the expiry, so nothing is lost. A program that sets the timer again after `ECANCELED` sees no difference.
4. **Do sleeps until a time of day stay in the C library (draft 2)?** They belong to one thread, which cannot be passed on, so they have none of D41's
   problems. *Recommended:* they stay.
5. **How does a script continue a stopped `spawn` job (draft 8)?** *Recommended:* `fg` and `bg` take the job as well as a number.
6. **Inside `confine`, may a program write in the working directory when no grant covers it (draft 9)?** *Answered by the owner, 2026-12-30:* the general rule, with no
   exception. The recommendation was no, and draft 9's item 2 had a sentence that said so; asked whether to drop it, the owner answered "Yes, drop it".

Also for the owner's information, not a question: **draft 9 alone does not let a script write in `/home`**, because `/home` is part of the
read-only boot image. See draft 9, "What it does and does not reach".

---

# Part 1. Wall-clock timers (D41)

## What the system does today

- A kernel timer runs on the monotonic clock or a CPU clock (`abi/src/lib.rs:1624`; SYSCALLS, "Timers").
- The C library of the process that armed a `CLOCK_REALTIME` timer keeps the time of day and moves the timer at a step
  (`libc/src/ptimer.rs`: `stepped` 439, `turn` 461, `fd_arm` 1049). INVARIANTS CK6 says that only this process does, and names the limit in `exec`.
- `clockd` writes its page and then raises the step event (`daemons/src/bin/clockd.rs:88`). A program holds that event with WAIT, DUPLICATE and
  TRANSFER (OD487).
- D41 lists what follows: after the arming process ends, nobody turns the timer; another holder's read does not say cancelled; and another holder's
  re-setting is overwritten at the next step.

## Draft 1. KERNEL-V1-SPEC

**Today** (amendment 2026-12-03, item 1):

> The wall clock is not a kernel clock: a program that wants a wall-clock deadline arms a monotonic timer and re-arms it when `clockd`'s clock steps.

---

### Amendment 2026-12-30: a timer can be armed for a time of day, and the kernel turns it when the clock is set (D41) — **user-approved**

*(The approval paragraph is written when the owner approves.)*

It changes section 3.6, as amended on 2026-12-03.

1. **The sentence replaced.** "The wall clock is not a kernel clock: a program that wants a wall-clock deadline arms a monotonic timer and re-arms
   it when `clockd`'s clock steps." becomes: "The kernel does not know the time of day and tells it to nobody. It keeps what a **clock** object says about
   how wall time follows from the monotonic clock, and uses it for one thing: to turn the timers armed on that clock."

2. **A clock is a kernel object.** `clock_create(job)` makes one, charged to the job, with a creation policy of its own. It holds an offset and a
   frequency correction, both 0 at first. Its handle has DUPLICATE, TRANSFER, WAIT, INSPECT and SET.
   - `clock_set(clock, record)` needs **SET**. The versioned record holds the offset, the frequency correction and flags. The flag `STEP` says that the time jumped.
   - With `STEP`, the clock's signal STEPPED is raised. Every step is an edge.
   - The holder of SET decides who may set the clock. The kernel adds no other rule.

3. **A timer can be armed on a clock.** `timer_set` takes the clock `CLOCK_WALL`, with the clock object as its subject (INSPECT). The deadline and the period are
   in wall time.
   - The timer keeps the wall deadline it was given. The time at which it fires is always worked out from that, never from an earlier result.
   - It holds no reference to the clock. If the clock object ends, the timer fires when the clock last said.
   - The TIMER topic shows the wall deadline.

4. **`clock_set` turns the timers.** When it returns, every timer armed on the clock fires by the new setting, whoever holds the timer.
   - A timer never fires before its wall deadline. One whose deadline has passed by the new setting fires at once.
   - An expiry that is already signalled stays signalled.
   - A timer set, taken or moved to another hart while a `clock_set` runs is placed by the new setting or turned by the call. None is missed.
   - The call allocates nothing. Its work is in bounded slices, with a preemption point between them, and it finishes even if its caller is killed.

5. **`CANCEL_ON_SET`** is a flag of `timer_set` for a timer on a clock. A step raises the timer's signal.
   - The next `timer_take`, by any holder, answers that the timer was cancelled. It says so once for a step, and the timer stays set for its time.
   - An expiry that was not yet taken is given by the `timer_take` after that.
   - A `timer_set` with the flag, on a timer that has such an answer outstanding, arms the timer and gives the answer.

6. **A timer's holders are equal.** What a timer is set for is kept in the timer. It crosses `process_clone_handles`, a channel and a started program with the
   handle, and nothing else has to be handed over. A new `timer_set` by any holder replaces all of it.

7. **Locks.** There is no new lock class, and the lock order is unchanged. A timer armed on a clock is in its hart's queue like any other. No call takes two harts'
   queues, or a clock's lock and a timer's, at once.

8. **Checked by:** a reference model of the timer with a clock; the schedule explorers, with `clock_set` against set, take, cancel, close, expiry
   and a hart going offline; and suite tests in which the arming process ends before the step.

---

**For the owner:** a timer set for 09:00 fires at 09:00 by the clock on the wall, whichever program holds it and whoever set the clock.

**How it can be built** (for the reviewer; not spec text):

- *ABI.* Two new calls, one value of `timer_set`'s `clock`, one flag, and a second result from `timer_take` and `timer_set`. All are additive: a minor version.
- *Lock order.* `clock_set` publishes the setting under the clock's `OBJ` and lets go. For one hart at a time it takes `TIMERQ`, collects at most 16 of
  that hart's wall timers and lets go. Then, for each, it takes the timer's `OBJ` and then its `TIMERQ`, as `timer_set` does (TM1).
- *No missed timer.* A path that queues a wall timer reads the clock's setting inside its `TIMERQ` hold. The setting is two copies under a count, so the read takes no
  lock. An expiry reads it again under the timer's `OBJ`, and puts the timer back if it would be early.
- *Per-event cost.* Arming a monotonic timer gains nothing. No global lock is added (`CONCURRENCY.md`, rule 7).
- *`docs/reference/INVARIANTS.md`.* CK6 becomes "**The kernel turns a wall-clock timer at a step, whoever holds it; never early, and never converted twice.**" Its limit
  for a `timerfd_settime` during an `exec` goes. CK2 gains the order "page, then `clock_set`". CK4's rights gain INSPECT. TM1 and TM2 gain the walk and its bound.

## Draft 2. FS-SPEC

**Today** (section 7, and items 2, 3 and 5 of the amendment of 2026-12-20 (second)):

> The kernel clock is monotonic (OD91) and stays so: **wall time is a service, not a kernel feature.**

> **The step event.** `clockd` raises an event at each step of the clock, a `Set` among them.

> A timer or a timed wait on `CLOCK_REALTIME` turns the absolute time into a monotonic one and binds the step event to turn it again. `TFD_TIMER_CANCEL_ON_SET` is that event.

The section 7 sentence stays true with draft 1, and needs only a pointer.

---

### Amendment 2026-12-30: `clockd` sets the kernel's clock object, which turns the timers (D41) — **user-approved**

*(The approval paragraph is written when the owner approves.)*

It changes section 7 and the amendment of 2026-12-20 (second).

1. **Section 7.** After "**wall time is a service, not a kernel feature.**" comes: "`clockd` decides the time and answers for it. The kernel keeps only the setting
   `clockd` gives its clock object, to turn the timers armed on it (KERNEL-V1-SPEC, amendment of 2026-12-30)."

2. **The step event is the clock object.** Item 2's "`clockd` raises an event at each step of the clock, a `Set` among them." becomes: "`clockd` alone holds the
   clock object with SET. At each change it writes the page and then calls `clock_set`, with `STEP` when the time jumped, a `Set` among them. The object's signal
   is the step event." The rest of item 2 stands.

3. **Timers.** Item 3's "A timer or a timed wait on `CLOCK_REALTIME` turns the absolute time into a monotonic one and binds the step event to turn it again.
   `TFD_TIMER_CANCEL_ON_SET` is that event." becomes: "An absolute timer on `CLOCK_REALTIME`, a timerfd or a POSIX timer, is armed on the clock object, and the kernel turns it.
   `TFD_TIMER_CANCEL_ON_SET` is `timer_set`'s `CANCEL_ON_SET`. A timed wait on `CLOCK_REALTIME` turns its own absolute time into a monotonic one and binds the step
   event to turn it again. A timer for a length of time is a monotonic timer."

4. **A timer follows the clock it was armed on.** One passed to another session keeps following the clock of the session that armed it, until it is set again.

5. **Checked by**, in addition to item 5 there: a timerfd shared by `fork`, by starting a program and over a socket, whose arming process has ended, across a step
   forwards and a step backwards, with and without `TFD_TIMER_CANCEL_ON_SET`.

---

**For the owner:** `clockd` still owns the time; it now also tells the kernel when it changes, and programs have nothing to do.

**Library machinery this lets us delete:**

- in `libc/src/ptimer.rs`: `stepped`, `turn`, the records and carried counts of wall-clock timers, `walls_take`, `fd_adopt`, `fd_left`, `fd_cancelled`, `fd_back`, and the
  signal thread that a wall-clock timerfd starts;
- the bundle's `TimerWall` record (`fdbundle/src/lib.rs:248`, `libc/src/bundle.rs:404` and `:941`) and its hand-over in `libc/src/spawn.rs` and `libc/src/fd.rs`;
- `clockmodel`'s `reconvert` (`clockmodel/src/page.rs:82`).

The page, `clock_gettime`, and the turning of sleeps (`libc/src/wallclock.rs`) stay.

## Draft 3. S4-SPEC, the clock role

The task named two specs for D41; this third is needed as well.

**Today** (amendment 2026-12-30, OD487):

> `ClockStep` is given with WAIT, DUPLICATE and TRANSFER, not WAIT only: TRANSFER because the event arrives in the startup message, and DUPLICATE so that `fork` copies it. No program can raise it.

---

### Amendment 2026-12-30 (second): `ClockStep` names the clock object (D41) — **user-approved**

*(The approval paragraph is written when the owner approves.)*

The role `ClockStep` (item 4 of the amendment of 2026-12-20 (fifth), and the amendment of 2026-12-30) names the session's clock object (KERNEL-V1-SPEC, amendment of
2026-12-30), whose signal is the step event. It is given with WAIT, DUPLICATE, TRANSFER and INSPECT: INSPECT is what arming a timer on it needs. No program is given SET,
so no program can set the clock or raise the signal.

---

**For the owner:** programs get the same thing at start as now, with one more right, and still cannot change the clock through it.

---

# Part 2. Wording that no longer matches

## Draft 4. The terminal: who keeps the foreground group and who writes the page

**Today.** S4-SPEC, amendment 2026-12-20 (fifth), item 5:

> `consoled` keeps, for each terminal, its session and its foreground process group. It signals through a connection to `pidd` that may signal only that terminal's session.

> The shell gives the terminal to a pipeline's group with `tcsetpgrp`, through `pidd`, which checks that the group is in the terminal's session and tells `consoled`.

> `consoled` publishes the foreground group in a read-only page that each of the terminal's clients maps.

and USER-VIEW-SPEC, amendment 2026-12-20 (third), item 6:

> `consoled` publishes the terminal's foreground group in a read-only page each client maps.

**What the system does** (OD486, OD488, OD492):

- `sessiond` has `pidd` make the terminal, and `consoled` gets one end of a channel. No message is written on it. `consoled` raises signal bits there: hang-up, interrupt, quit,
  suspend and kill (`proto/src/pid.rs:152-166`).
- `pidd` holds the session and the foreground group, and applies each bit (`daemons/src/bin/pidd.rs`, `terminal_signals`).
- `pidd` makes and writes the page (`pidd.rs:1263`, `:1306-1332`). `consoled` only passes the change bits on to clients (`daemons/src/bin/consoled.rs:278-287`).
- `consoled` also tells the shell of the interrupt, quit, suspend, escape and hang-up (`consoled.rs:255-267`).

---

### S4-SPEC, amendment 2026-12-30 (third): the terminal's session and foreground group are kept by `pidd` (OD486, OD488) — **user-approved**

*(The approval paragraph is written when the owner approves.)*

It changes items 5 and 6 of the amendment of 2026-12-20 (fifth).

1. The first bullet of item 5 becomes: "`pidd` keeps, for each terminal, its session and its foreground process group. `consoled` holds, for each terminal, one end of a channel to
   `pidd` on which it writes no message. It raises one of five signals there: interrupt, quit, suspend, kill and hang-up. `pidd` sends the matching signal to the terminal's
   foreground group, and for a hang-up to the session's leader too. Raising one is never refused, and one raised twice before `pidd` acts counts once, as a pending POSIX signal does."

2. The fourth bullet, "through `pidd`, which checks that the group is in the terminal's session and tells `consoled`", becomes "through `pidd`, which checks that the group is
   in the terminal's session".

3. The fifth bullet becomes: "`pidd` writes the foreground group in a read-only page that each of the terminal's clients maps. `consoled` passes on to its clients that the page has changed."

4. Item 5 gains: "`consoled` tells the shell of a key's signal before the group is sent it. A program of the pipeline that is started after the key was typed is sent the signal by the shell."

5. In item 6, "a connection to `pidd` that may signal only its terminal's session" becomes "for each terminal, a channel to `pidd` on which it can only report a key or a hang-up", and
   "consoled holds no process handle, and may signal only its terminal's session" becomes "consoled holds no process handle and names no process or group".

### USER-VIEW-SPEC, amendment 2026-12-30: `pidd` writes the terminal's page (OD488) — **user-approved**

*(The approval paragraph is written when the owner approves.)*

In item 6 of the amendment of 2026-12-20 (third), "`consoled` publishes the terminal's foreground group in a read-only page each client maps." becomes "`pidd`, which keeps the
terminal's foreground group, writes it in a read-only page each client of the terminal maps."

---

**For the owner:** nothing you see changes; the console now knows less, and the one server that knows about processes keeps all of it.

## Draft 5. S4-SPEC, `ipchog`

**Today** (section "S4.5b"):

> `ipchog` fills sockets and makes events until refused (`ipchog: queued 192 KiB`, then a count of events), twice with identical results

**What the system does.** `ipchog` prints three lines and has no limit of its own; the session's quota refuses it (`init/src/bin/ipchog.rs:50-74`). The two runs are not identical. The message
figure is. The socket and event figures share what is left, and are compared together, within 32 KiB (`scripts/uv5_sessions_test.py:58-70`).

---

### Amendment 2026-12-30 (fourth): what `ipchog` prints — **user-approved**

*(The approval paragraph is written when the owner approves.)*

In section S4.5b, "`ipchog` fills sockets and makes events until refused (`ipchog: queued 192 KiB`, then a count of events), twice with identical results" becomes: "in a session with a quota, `ipchog`
queues messages, fills sockets and makes events until each is refused (`ipchog: queued N KiB in messages`, `ipchog: queued N KiB in sockets`, `ipchog: made N events`). A second run
queues the same amount in messages, and the same in sockets and events together to within 32 KiB, an event counting as half a KiB".

---

**For the owner:** the test still shows that a greedy program is stopped and that what it took comes back; the text now says what it prints.

The same paragraph of S4.5b also says "Programs also get an object quota (256) and 192 KiB of queued IPC data"; the amendment of 2026-12-15 (OD409) already removed those limits, so it is left alone.

## Draft 6. USER-VIEW-SPEC, the quota's kernel memory

**Today** (amendment 2026-12-15, item 1):

> A quota bounds the session's programs together (S4-SPEC 4.5b): pages, the kernel memory and queued data they cause (an eighth each), and their processes.

**What the system does** (`profile/src/lib.rs:550`, `apps_limits`). Queued data is an eighth, with no floor. Kernel memory is the larger of an eighth and **1 MiB for each process the quota allows**. A profile of
32 MiB and 16 processes gets 16 MiB, not 4. With `processes` alone it is that many MiB. S4-SPEC's amendment of 2026-12-15 already says so.

**The claim given was not exact:** there is no flat floor of 1 MiB.

---

### Amendment 2026-12-30 (second): the kernel memory a quota allows — **user-approved**

*(The approval paragraph is written when the owner approves.)*

In item 1 of the amendment of 2026-12-15, "pages, the kernel memory and queued data they cause (an eighth each), and their processes" becomes: "pages; the queued data they cause, an eighth of the memory; the kernel
memory they cause, the larger of an eighth of the memory and 1 MiB for each process the quota allows; and their processes".

---

**For the owner:** a session that is allowed many processes also gets the kernel memory to start them.

**Found beside it, not drafted.** The next sentence there says "held bytes an eighth of the quota, file bytes the quota". The code also caps them at 1 MiB and 6 MiB, what all of a session's programs share on the memory
file server (`PROGRAMS_POOL`, `profile/src/lib.rs:578`). No spec says so. It matters more with draft 9, since these are the bytes a script's files use.

## Draft 7. SHELL-SPEC, `jobs` and `spawn`

**Today.** Amendment 2026-11-18:

> The `spawn` jobs of section 5.2 (J1 to J10) are unchanged: they are values a script holds, not entries of this table.

but amendment 2026-12-20, items 3, 4 and 5:

> `jobs`, `fg`, `bg`, `wait` and `disown` act on a job's process group.

> A background job that finished is told once, at the next prompt.

> `jobs` shows it as stopped.

and J6:

> `kill $job` ends the job (the `KILL` right on its handle; no signals in v1).

**What the system does** (OD488 (5)). The first sentence holds: `jobs` lists only jobs that were stopped at the terminal and those `bg` set going. `wait` takes a `spawn` job, not a number. `fg`, `bg` and `disown` take a number,
not a `spawn` job (`ish/src/builtins.rs:850-862`). A `spawn` job that stops while it is waited for is said once, `sh: NAME: stopped` (`init/src/bin/sh.rs:1059`). `kill $job` sends SIGKILL to the job's group (`sh.rs:3922`).

---

### Amendment 2026-12-30: the job table and the jobs a script holds (OD488) — **user-approved**

*(The approval paragraph is written when the owner approves.)*

1. **There are two kinds of job.** A job of the **table** is a command that was stopped at the terminal, or that `bg` set going; it has a number. A `spawn` job is a value; it has no number, and `jobs` does not list it. Each has a process group of its own.

2. In item 3 of the amendment of 2026-12-20, "`jobs`, `fg`, `bg`, `wait` and `disown` act on a job's process group." becomes "`fg`, `bg` and `disown` take a job of the table by its number, and `wait` and `kill` take a `spawn` job. `fg`, `bg` and `kill`
   act on the job's whole process group."

3. In item 4 there, "A background job that finished" becomes "A job of the table that finished".

4. In item 5 there, "`jobs` shows it as stopped." becomes "`jobs` shows a job of the table as stopped. For a `spawn` job, a `wait` that finds it stopped says so once, `sh: NAME: stopped`, and goes on waiting."

5. J6 becomes: "`kill $job` ends the job: SIGKILL to every program in its process group."

---

**For the owner:** `jobs` is for what you stopped by hand; what a script starts with `spawn` stays in the script's variable.

## Draft 8. SHELL-SPEC, continuing a stopped `spawn` job

**The question is real.** `bg $job` answers "bg needs a job number, got …". No builtin gives a job's PID, so BusyBox's `kill -CONT` needs a number the script can only find by searching `ps`. A plain `wait $job` then waits until something else continues the
job. The usual cause is a background job that reads the terminal.

| | A script writes | For | Against |
|---|---|---|---|
| **A (recommended)** | `bg $job`, or `fg $job` | No new word. One rule: `fg` and `bg` take a number or a job. `fg` also solves the usual cause, since it gives the job the terminal; after `bg` such a job stops again at its next read. | The two builtins take two kinds of argument. |
| B | `resume $job` | A plain word, only for `spawn` jobs. | A second way to say `bg`, and it does not give the terminal. |
| C | `kill { "signal": "CONT" } $job` | Would later serve every signal. | "kill" to continue surprises whoever does not know Unix, and it does not give the terminal. |

Text for A, as a further item of the amendment in draft 7. If it is chosen, item 2 there says "a job of the table by its number, or a `spawn` job" for `fg` and `bg`:

---

6. **`fg` and `bg` take a `spawn` job as well as a number.** `bg $job` lets a stopped job run on. `fg $job` also gives it the terminal and waits for it; `wait $job` gives its result afterwards. Each is an error that says why when it cannot be done: the job has ended, `bg` of a job
   that is running, or `fg` in a shell that has no terminal.

---

**For the owner:** a script can wake a job it started, with the words you already use at the prompt.

A script still cannot *ask* whether a job is stopped: `poll $job` gives `null` for a stopped job as for a running one. That can wait until somebody needs it.

## Draft 9. A program may write where it can see

**Today.** S4-SPEC, section 4, the rows of the shell and of confined programs, section 8, and default 2 of section 14:

> root connection to memfs (read-only)

> `CWD` (fresh read-only connection)

> a fresh read-only `CWD` connection (`"."`)

> A child's `CWD` is read-only.

USER-VIEW-SPEC, Q12, names no rights:

> the current directory's subtree, standard input, output and error, and a few `/dev` entries

**What the system does.** The shell opens the working directory with READ and ENUMERATE for every program (`init/src/bin/sh.rs`, `start_inner`: `want`, and `mem_conn` at 2567) and mounts it as not writable (2637). `/dev`, `/tmp` and `/run` are already mounted
writable. **The spec's rule does not even hold for all children today:** a program started by a C program gets the starter's own directory connection, with its rights, in place of the shell's (`libc/src/fd.rs:2229-2256`; USER-VIEW-SPEC, amendment
2026-12-20, item 6).

---

### S4-SPEC, amendment 2026-12-30 (fifth): a program may write where it can see — **user-approved**

*(The approval paragraph is written when the owner approves.)*

1. **The rule.** What a program may do at a place follows from what is mounted for it there, and with what rights. A place is mounted writable, the working directory included, unless the place is itself read-only (the boot image, the tree of `/dev`, `/proc`) or the program's starter
   may not write there.

2. **What is mounted by name keeps the rights it names.** A grant of `confine` and a volume in `/etc/trusted` are mounted as written, and the `/` that `/etc/trusted` gives stays read-only.

3. **Sentences replaced.**
   - Section 4, the row of `ls`, `cat`, `echo`: "`CWD` (fresh read-only connection)" becomes "`CWD` (fresh connection, with the rights of item 1)", and its last column, "READ+ENUMERATE", becomes "`CWD`: as item 1".
   - Section 4, the row of `sh` gains: "a second root connection to memfs, all rights but PUBLISH, from which its programs' connections are made".
   - Section 8: "a fresh read-only `CWD` connection (`"."`)" becomes "a fresh `CWD` connection (`"."`) with the rights of the amendment of 2026-12-30 (fifth)".
   - Section 14: "read-only child `CWD`" leaves the list, and default 2, "A child's `CWD` is read-only.", becomes "A child may write in its `CWD` where its starter may and the place is not read-only."

4. **Who pays.** What a program makes in its working directory is charged to its own account on the file server, as in its `/tmp`.

### USER-VIEW-SPEC, amendment 2026-12-30 (third): the rights of the default namespace (Q12) — **user-approved**

*(The approval paragraph is written when the owner approves.)*

Q12 gains, after "(`null`, `zero`, `urandom`, `tty`)": "Each is mounted with the right to write unless the place is itself read-only or the program's starter may not write there (S4-SPEC, amendment of 2026-12-30 (fifth))."

---

**For the owner:** a program, a script and everything a script starts can change files in the directory they were started in, if the directory can be changed at all and whoever started them could change it.

### Does it hold later?

The rule speaks only of what is mounted and with what rights, and says a starter hands on no more than it has. It stays true when each job has a namespace of its own, and nothing in it has to be taken back.

**Trusted programs are not touched**, but only because item 2 says so. With "a program may write where it can see" alone, `ls` and `cat`, which see all of `/`, would get a writable `/`.

### Traced: a script and what it starts

An `ish` script is run by the shell itself (`ish/src/repl.rs:93`), so its programs are started by the shell. A BusyBox `sh` script is a C program, `busybox`, whose programs are started through its spawn grant.

| Case | Today | With the small change in `sh.rs` |
|---|---|---|
| `ish` script starts a program | Read-only | **Writable** where the place is |
| The same after `cd sub` in the script | Read-only; the shell opens the new directory for each start | **Writable** where the place is |
| `ish`'s own `> file` | Only under `/tmp` (`store`, `sh.rs:4101`), whatever the directory | The same. **Needs more:** `store` has to follow the rule too, once anything but `/tmp` is writable |
| BusyBox script: its own files (`> file`) | Read-only | **Writable** |
| It starts a C program (spawn grant) | The script's own directory connection, with its rights | **Writable** if the script's is |
| The same after `cd sub` | `chdir` asks for the write right and falls back to read (`fd.rs:1292`), so it gets what the old connection had | **Writable** if the start directory was; into its own `/tmp`, writable today |
| It starts a native (Rust) program | The shell's mount of the directory the script was *started* in, read-only | Writable only if the change covers this path (step 2 below). **Needs more after `cd`:** native programs do not read the bundle, so they still get the script's start directory |
| `fork` | The same connection, copied | **Writable** if the parent's is |
| `exec` | The caller's connection, in the bundle, and the caller's accounts | **Writable** if the caller's is |

`may_pass_on` (`shell-core/src/lib.rs:188`) needs no change. It is not asked about `.` today, so the shell must look at the starter's `.` itself.

### What changes in `sh.rs`

1. `start_inner` asks for WRITE and CREATE on `.` as well, and falls back to READ and ENUMERATE when the server says the place is read-only. Any other failure ends the start, as now.
2. For a program started by a program, it asks only if the starter's own `.` is recorded as writable.
3. `ns_push` records whether `.` is writable, so that the next program down is held to it.
4. `table()` shows `.` as `rw` or `r` as it is, and with it `ns` and what `confine` may grant.

**Files are paid for.** The connection is opened from the program's own account (`mem_conn`, `sh.rs:2390`), so the server charges what is made on it to that account and to each account above it. When the program ends, its files pass to the session's programs' account
(OD198). All of them together have 6 MiB. If a program has no account, the shell's read-only root is used, and the fallback of step 1 applies.

### What it does and does not reach

- **`/home` stays read-only.** It comes from the boot image, and `memfsd` locks everything but `/tmp` and `/run` (`daemons/src/bin/memfsd.rs`, `build_tree`). With this rule alone, a working directory is writable only at or below `/tmp` and `/run`, and those two through `/`. For a script
  started in `/home` to write there, the user's home volume (USER-VIEW-SPEC section 7) is needed.
- **A new risk, in `/tmp`.** Every program's private `/tmp` is a directory `j<N>` inside the shell's `/tmp`. A program started with `/tmp` or `/` as its directory can read the others' private files today; with this rule it can change and delete them too.

**What a script still cannot do because it cannot see the place** (read from `pathres/src/lib.rs:105-160`; for information only):

- Name its own directory by its full path. In a program started in `/home/sub`, `./x` works, and `/home/sub/x` is not found, since only `.` is mounted there. `"$PWD/x"` fails for the same reason.
- `cd ..` out of the directory it started in, or back to that directory after `cd sub`.
- Read `/etc` or `/home`, list `/bin`, or reach a volume under `/mnt`, unless `/etc/trusted` or `confine` gives it. Programs are still started by name.
- See the shell's `/tmp`: its own `/tmp` is a fresh one. A file that `ish` wrote to `/tmp/x` is not at `/tmp/x` for the program, but it is at `./x` if the program starts in `/tmp`.

---

# Points in the task that were not as stated

- **D41 needs three specs, not two:** S4-SPEC's `ClockStep` as well (draft 3).
- **There is no machine-wide clock** to step: each session has its own (question 1).
- **"An eighth each" lacks more than a 1 MiB floor:** the floor is 1 MiB for each allowed process, and only for kernel memory (draft 6).
- **S4-SPEC's read-only working directory** already does not hold for what a C program starts (draft 9).
- **J6 of SHELL-SPEC** is out of date too; it was not on the list (draft 7).
