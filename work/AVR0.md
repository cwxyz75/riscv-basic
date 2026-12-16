---
id: AVR0
kind: slice
title: "The async-vmo epic (umbrella): a kernel read request, so a server reads a client's VMO with no thread; the pager's waiters indexed by page; T377's worker threads replaced"
area: kernel
horizon: long
complexity: H
change_risk: H
epic: async-vmo
blocked_by: [LLIM0, QDEF0, VID0]
refs: [OD416, OD406, OD415, KERNEL-V1-SPEC, OS-ARCHITECTURE, S4-SPEC, CONCURRENCY, T354, LLIM3, QDEF1]
---

**Purpose.** T377 (on `epic/libc-limits`) made a VMO legal tender: a server accepts a client's VMO whatever backs it, and reads it in a
thread of its own (`rt::offload::Task`) so that a client's pager stalls only its own request. That thread, its 256 KiB stack and its
buffer are charged to the server's job, and 16 stalled programs take a quarter of the session services' threads (D18). The owner chose
D18's option 3 (2026-12-16): the kernel reads asynchronously. This epic builds the **read request** (OD416; the contract is
KERNEL-V1-SPEC's second amendment of 2026-12-16, which the planning PR made with the OS-ARCHITECTURE and S4-SPEC amendments of the
same day) and replaces every worker thread T377 added.

**D18 is answered** by OD416. D18's file lives on `epic/libc-limits`, not on `main`: the manager of that combined epic closes it in the
epic's closing commit (`scripts/work.py done D18 "answered: option 3, the asynchronous read (OD416); built by the async-vmo epic (AVR0)" <PR>`).

**When it starts.** Only **after the combined branch `epic/libc-limits` (libc-limits, quota-defaults and net-limits) has landed on
`main`**: AVR3 to AVR5 rewrite code T377 added there (`rt/src/offload.rs`, the launcher's `spawn_job`, the shell's `PendingSpawn`,
`VmoSource::with_cancel`), and AVR5 relies on QDEF1's long-lived broker port. It also follows the `vmo-ids` epic (VID0): the index of
AVR1 is keyed by the VMO uid OD415 adds, and VID1 changes the same pager-wait records. `blocked_by` names the umbrellas LLIM0, QDEF0
and VID0; whoever closes each of them takes it off this item and AVR1 (`work.py check` refuses a closed blocker).

## The owner's constraints, and where each is met

| Constraint | Met by |
|---|---|
| No scan of an unbounded collection; removals O(1) or O(log n); step counts at two sizes | AVR1 (the pager's waiters by page: an intrusive tree, a chain per page, a first-come list of unsent requests); AVR2 (a request is found by its handle, its registration by its own node); AVR3 to AVR5 (requests keyed in maps by the port key). Step-count tests in AVR1, AVR2 and AVR3 |
| No promiscuous locking | No new lock class. Request body: its own `OBJ` (7). Pager index: the pager's `OBJ` (7). Page state: the family's `VMO` (14), inside the pager's `OBJ` for the look-and-register only. Never two `OBJ` in one hold; no one-instance lock on any step. Lock census on AVR1 and AVR2 (CLAUDE.md's exception) |
| No RETRY-like semantics; no call waits | The kernel runs the read's steps itself (the creating call, then the ender of each wait). `vmo_read_async` and `vmo_read_result` never block on a pager and never answer RETRY; failures are QUOTA, NO_MEMORY, the handle and argument statuses, and the outcome that ended the read. No tick, no deadline |
| A VMO is legal tender; a stalled pager costs its own client | Every backing is read (AVR2's suite tests, one per backing). Record and buffer are charged to the job the server names: the client's (AVR4, AVR5) |
| Cancel by closing a handle frees everything; one outcome | One handle, no DUPLICATE or TRANSFER; invariant AR1; a loom model of the state word and a shuttle model of the whole against a reference (AVR2) |
| Memory is the limit (OD406) | No count of requests anywhere; fallible admission at the call |
| Rights, unforgeability, lock order | READ on the VMO; MANAGE on the job (AC4); the request's handle cannot be copied or sent; the order in force is unchanged |

## The children, in order

| # | Item | What | Size (lines of diff) | Review | Blocked by |
|---|---|---|---|---|---|
| 1 | AVR1 | Kernel: a pager's waiters are an index by (VMO uid, page), not a walked list; a full request channel is written to by the pager's own read, not by a waiter's tick | 1000-1300 | **Fable** (own PR), lock census | LLIM0, QDEF0, VID0 |
| 2 | AVR2 | Kernel: the read request (`vmo_read_async`, `vmo_read_result`, close cancels), its steps, charge and models; SYSCALLS, INVARIANTS (AR1), TEST-TOOLS | 1600-2100 | **Fable** (own PR), lock census | AVR1 |
| 3 | AVR3 | `rt`: the safe wrapper (`rt::aread`), the long-read sequencer as pure host-tested logic, a resumable ELF load | 800-1100 | default | AVR2 |
| 4 | AVR4 | The launcher: a start is a sequence of reads on the service loop, charged to the program's job; the answer carries the job handle | 800-1000 | default | AVR3 |
| 5 | AVR5 | The shell: a broker's strings read as a request charged to the asking program; `rt::offload` and the cancel-by-interrupt machinery deleted; T377's tests rewritten | 600-800 | default | AVR4 |

AVR1 and AVR2 each keep their own PR (kernel concurrency, Fable). AVR3, AVR4 and AVR5 may share one feature PR if the manager prefers
(default review; AVR4 and AVR5 both need AVR3's wrapper and AVR5 deletes what AVR4 stops using), but AVR5's deletions must not land
before AVR4's launcher. A smoke by hand on the epic after AVR2 is a reasonable checkpoint (the pager path of every boot changes).

## Call sites: what is converted and what is not (audit of `epic/libc-limits` at b3f52c60)

Converted (a server reading memory a less trusted party supplied):
- the launcher's copy of a request's strings VMO (`rehome_strings`, `init/src/bin/launcher.rs`) and its read of the image VMO (`spawn_job`,
  through `rt::spawn`'s `VmoSource` and `copy_segment`): AVR4;
- the shell's read of a program's strings VMO (`read_strings_vmo`, `PendingSpawn`, `init/src/bin/sh.rs`): AVR5;
- `hello`'s `offload` and `shellpager` modes and the suite's four T377 tests: AVR5.

Not converted, and why:
- `rt::startup::take_block` (a child reads its own startup strings): the VMO comes from its parent, the thread is the child's own, and
  a stall costs only the child.
- `rt::spawn::label_process` (259 bytes of the strings): it reads the launcher's own copy, made by the converted read.
- `rt::direct` and libc's file reads and writes, libc's `mmap` of a file, stdio: a program reading a file server's pager VMO on its own
  thread: the direction in which a wait is the waiter's own (OD395 covers its priority). `rt::direct`'s loop on RETRY is T354's.
- fsd and memfsd: the file protocol carries channels only; neither is ever given a client's VMO. fsd's reads are of its own pager and
  scratch VMOs and "never wait for the pager".
- netd, netdrv, blkd, rngd, clockd, dhcpc, devmgr, authd, sessiond, init: every VMO they read or map comes from the boot image or from
  their supervisor (netsup, devmgr), at startup.
- consoled, procd, registryd, devd, memd: they take channel, job and process handles, never a VMO.
- `vmo_read`'s own RETRY after a pager wait, and the 10 ms tick of a **thread's** pager wait: T354's (AVR1 makes the tick unnecessary
  for a full channel but leaves a thread's wait as it is).

## How each is checked

Acceptance checks are written first and watched to fail. The engineer runs each host test once, targeted; the feature gate only builds
(OD405); host tests, models and boots run at the epic gate. No test waits on time: a stall is a pager the test holds and releases.

| Item | Host | Suite or shell test | QEMU only |
|---|---|---|---|
| AVR1 | `kcore/tests/pager_index.rs` (the index against today's `VecWaiters` rules as the reference, seeded); step counts at 1,000 and 100,000 pages waited for; the existing `ksys` pager tests unchanged | the existing pager, swap and writeback suite tests unchanged; `a_full_pager_channel_is_written_when_the_pager_reads` | none new |
| AVR2 | `kcore/tests/aread_model.rs` (steps and outcomes against a reference); `aread_loom.rs` (the state word: close against each step boundary); `ksys/tests/aread_concurrency.rs` (shuttle: supply, fail, death, shrink, close); `aread_steps.rs` (two sizes); `ksys` call tests (errors and their order, the ledger exact) | one test per backing; a stalled pager with a second request served; cancel; the caller's death; the pager's death; quota refusal; `abi-conformance` | none new |
| AVR3 | the sequencer and the resumable load against the one-shot loader on the same images, with a fake that completes in every order | `a_long_read_is_a_sequence_of_requests` | none |
| AVR4 | `proto::launch` goldens (the answer's job handle) | T377's launcher tests rewritten: stalled image, stalled strings, a second start served meanwhile, the client gone; the launcher has one thread | none |
| AVR5 | `shell-core` if the broker tables change | T377's four tests rewritten to count **no** thread and an exact ledger for the program's job | s4e: `hello shellpager` and `gone` unchanged in what they show |

Mutation checks are named in each item and reported in its PR.

## Done

Every child merged with its review and the epic gate (smoke; one, two and four harts) green on the pull request into `main`. The closing
commit, made before that pull request is opened, runs `work.py done` for AVR1 to AVR5 and this item. D18 is not this epic's to close
(above). The spec amendments and OD416 were made by the planning PR; the reference documents (SYSCALLS, INVARIANTS, CONCURRENCY's notes,
LOCK-ALLOW, TEST-TOOLS) change in the children, with the code.
