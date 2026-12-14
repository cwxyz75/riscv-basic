# The IPC and synchronisation program: an addendum for its managers and engineers

Read this **in addition to** `docs/prompts/manager.md` or `docs/prompts/engineer.md`, after them. It applies to the epics
of the IPC and synchronisation program (eleven since 2026-12-06, twelve with `lock-audit` since 2026-12-07, seventeen with the fix plan's five since 2026-12-08) and to nothing else:

| Epic (branch `epic/<name>`) | Umbrella | Kind | Starts when |
|---|---|---|---|
| `as-scale` | `work/T335.md` | kernel | now |
| `kernel-scans` | `work/KSC0.md` | kernel | `as-scale` has landed on `main` |
| `wake-observers` | `work/WOB0.md` | kernel | `kernel-scans` has landed |
| `obj-split` | `work/OSP0.md` | kernel | `wake-observers` has landed |
| `lock-audit` | `work/LA0.md` | kernel | `obj-split` has landed (OD326; read `docs/prompts/lock-audit.md` too) |
| `ledger-scale` | `work/LGS0.md` | kernel | `lock-audit` has landed and its census record (LA7) is on `main` |
| `mem-locks` | `work/MLK0.md` | kernel | `ledger-scale` has landed |
| `thread-tables` | `work/TTB0.md` | kernel | `mem-locks` has landed (OD334; moved before the `OBJ0` area epics by OD337 (1)) |
| `obj0-registry` | `work/ORG0.md` | kernel | `thread-tables` has landed (OD330, OD331, OD337; its first children are the census paths, ORG5, and the deferred-work worker, ODV1) |
| `obj0-devices` | `work/ODV0.md` | kernel | `obj0-registry` has landed (OD332) |
| `obj0-memory` | `work/OMM0.md` | kernel | `obj0-devices` has landed (OD333) |
| `obj0-lifecycle` | `work/OLF0.md` | kernel | `obj0-memory` has landed (OD334, OD337) |
| `ipc-fast` | `work/IPF0.md` | kernel | `obj0-lifecycle` has landed |
| `obj0-delete` | `work/ODL0.md` | kernel | `ipc-fast` has landed (OD326 (7): `OBJ0` deleted, the allow-list holds only exceptions) |
| `libc-scale` | `work/LSC0.md` | userspace | now, beside the kernel epics |
| `epoll` | `work/EPL0.md` | userspace | `libc-scale` has landed (its EPOLLET child also waits for `wake-observers`) |
| `server-io` | `work/SIO0.md` | userspace | now (its file-path child waits for `libc-scale`) |

Everything in `CLAUDE.md`, `docs/reference/TESTING.md` and those prompts still holds:
- feature PRs into the epic, squash-merged when the feature gate is green;
- no routine local tests; CI is the check;
- soak and long runs only when the owner asks (OD142);
- no shortcuts or stand-ins, and spec files are the owner's.

Your tickets: `scripts/work.py list --epic <name>`; read the umbrella first (the order, the review each child gets, how each is
checked), then your child. Do not read the whole `work/` directory.

## Goal

A review on 2026-12-04 compared this system's IPC, waiting and synchronisation with Zircon, Linux, NT, seL4, QNX and XNU. The
primitive set is complete; what keeps it from being a real OS is how it is built. Today:
- one lock covers all object state;
- wakes are decided in one place, and the log they are decided from wakes everyone when it overflows;
- some calls visit every address space, every hart or every futex bucket;
- userspace has its own global locks, polling loops and per-call rebuilds.

The program makes every operation cost what its own objects cost, whatever the size of the rest of the system. The current limits
(64 processes, 64 harts, 256 descriptors) are not the design point; they will be raised a lot. A mechanism that is fine "because
there are only 64" is a defect here.

## The owner's answers (2026-12-04; OD275 to OD280 have them in full)

- **The lock model (OD276).** Per-process handle-table locks, per-object locks, a leaf lock per port's ready list, a residual
  global lock for what has no owner. Handle lookups take no lock: **epoch-based reclamation**, one participant per hart,
  never across a switch point.
- **The wait model (OD277).** Each object keeps its own observers and a stored signal word. The global dirty log goes. A
  handle's removal wakes only the waiters registered through it. An `EDGE` binding mode gives Linux's EPOLLET semantics. A port
  still cannot bind a port.
- **IPC (OD278).**
  - Buffered channels stay. Added: a reply-and-wait call, and `channel_call` takes at most two lock sections.
  - Ports get an NT-style **concurrency limit**, built now with a scheduler hook that T268 must keep.
  - A port's waiters are woken by **best effective priority, then most recent first**; its work items stay first-come.
  - Bulk I/O between processes is a user-space ring (`rt::ring`).
- **Harts (OD279).** A set sized from the device tree, at most 4096.
- **Userspace (OD280).**
  - epoll in libc over one port; eventfd over an event plus a shared counter page; timerfd and signalfd over existing objects.
  - Servers stay single-threaded with pipelined back-end calls.
  - Clients read and write a file through its pager VMO.
  - Read-write locks prefer writers.
  - The allocator is written here, with no third-party crate.
- **No global lock on a hot path (OD312, 2026-12-06).** No lock with a single system-wide instance is taken on a syscall, fault,
  wake, switch or timer or device interrupt in steady state. The allowed exceptions are: per-hart cache refills and drains
  (at most one take per batch), background threads' own state, per-hardware-unit locks, and admin calls. The models:
  - no residual `OBJ0` (OD316);
  - the job ledger as atomic counters with per-hart stock, with exact refusals and exact reports (OD313);
  - donation with per-thread locks and Linux's chain walk (OD314);
  - frames, the VMO store, large allocations, stack slots, entropy and thread tables off the hot paths (OD315).

  Each epic's tests count only the classes it removes; ODL3 checks the whole rule at the end, on the census (IPF4 folded into it, OD330).
- **Freeze (OD275, OD312).** Every kernel epic in the table lands before FZ1.
- **Acceptance is structural (OD275).** Suite tests read the per-class lock-take counters (KSC1) and the T192 cost-growth
  harness. They assert that a hot call takes no global lock and that its cost does not grow with unrelated objects, waiters,
  processes or harts. Scaling ratios from QEMU's emulator are printed and recorded in `bench/scaling.tsv`, **never gated**.

## The rules of these epics

- **The specs are amended and approved.** The amendments of 2026-12-04 are in W-SPEC, SCHED-SMP-SPEC (parts (a) to (d)) and
  KERNEL-V1-SPEC. Read the ones your ticket names before you start. If one is wrong, silent or in your way, stop and tell the
  owner. Nothing under `docs/specs/` is edited without the owner's permission. Engineers' own choices inside a ticket (names,
  record layouts, flag values, constants) go in a new OD entry.
- **The ABI** may change in place until the freeze (OD255). Each PR that changes it bumps the ABI version once. The same PR
  updates `abi/`, `rt::sys`, `abi_conformance.rs`, `syscall-tests.tsv`, SYSCALLS.md and INVARIANTS.
- **Reference documents change with the code, in the same PR:** INVARIANTS (the lock order and its rows), SYSCALLS
  (execution model, work classes, errors), TEST-TOOLS if a tool is added.
- **Tests (TESTING rule 8).**
  - Write the acceptance check first, and watch it fail once (one targeted run is an experiment, not a ritual).
  - Logic goes on the host: model tests against a reference, and loom or shuttle with negative controls for concurrency. Each
    is mutation-checked once, by hand.
  - Syscall behaviour goes in the suite; only what the machine shows goes in QEMU.
  - Concurrency code gets its model and its loom test before the kernel code.
  - Do not add a test "to see"; every test is an acceptance check or a regression guard for something this ticket changes.
- **CI economy (owner).**
  - A feature PR runs the feature gate only.
  - Smokes started by hand are limited to the **checkpoints the umbrella names**, at most two per epic.
  - **No smoke by hand before the epic's pull request into `main`**: that pull request runs the epic gate.
  - Soak and long runs: never, unless the owner asks.
  - If the epic smoke is red, `make epic-bisect` finds the commit.
- **Review.** The umbrella names each child's reviewer. Kernel concurrency, lock-order, wake-path and authority changes get a
  fresh-context **Fable** review in their own PR. Fix what a review finds in the same PR. That is the first review; any
  re-review follows `engineer.md`'s "Reviews" (only for complex fixes, by Opus, on the fix diff).
- **Finish the work.** Nothing is left behind as a shortcut or a "later". A new work item is written only for the three reasons
  in `CLAUDE.md`.
- **Closing.** The manager closes each child and the umbrella with `work.py done` in the epic's closing commit, made before the pull
  request into `main` is opened (`manager.md`, "Landing the epic"). It updates FZ1's `blocked_by` for the kernel epics, and **stops and reports to the owner** when its epic has landed.
