# Documentation (OS track)

Three kinds of document live here. Work lists do not: what is left to do is in `work/` (one file per item,
`work/README.md`), ordered by horizon (`work.py ready`). The home computer's documents stay in `home/`.

## specs/: what the system is meant to be

A spec describes the end state. It has no opinion about how far the build has got: what is done or left belongs in
`work/` (the docs check refuses progress words in a spec). A spec is versioned; a change to it is a **dated amendment
appended at the end** ("## Amendment 2026-12-01: ..."), saying what it replaces, so the history of the design stays
readable. The body is not rewritten. (Specs written before 2026-11-18 carry inline "Revision" notes where the
contract was settled differently while it was built; amendments from now on go at the end.)

| Spec | Subject |
|---|---|
| `specs/OS-ARCHITECTURE.md` | The whole OS: object model, memory, IPC, namespaces, drivers, the milestone ladder. Start here. |
| `specs/KERNEL-V1-SPEC.md` | The kernel that is frozen: targets, the system-library contract, memory, harts and power, hardening, how it is tested. Read after OS-ARCHITECTURE. |
| `specs/S4-SPEC.md` | S4: the first interactive system (boot image, launcher, memfs, console, shell). |
| `specs/S5-SPEC.md` | S5: SMP. |
| `specs/S6-SPEC.md` | S6: storage drivers (interrupt objects, virtio-blk, device tree, device manager). |
| `specs/S7-SPEC.md` | S7: the C library, threads on futexes, ported software. |
| `specs/W-SPEC.md` | W: targeted wake and ports as registrations. |
| `specs/T-SPEC.md` | T: kernel memory and cheap threads. |
| `specs/R-SPEC.md` | R: the service runtime. |
| `specs/SD-SPEC.md` | SD: the service directory and namespaces. |
| `specs/SCHED-SMP-SPEC.md` | The scheduler and the SMP execution model (the `L` work items are its tasks). |
| `specs/NET-DESIGN.md` | The network stack's architecture (S8 and S9). |
| `specs/NET-SPEC.md` | S8: the network stack's lower layers. |
| `specs/S9-SPEC.md` | S9: TCP, sockets in the C library, HTTP and DNS. |
| `specs/FS-SPEC.md` | doofs, the disk filesystem, and the wall clock. |
| `specs/IOMMU-SPEC.md` | DMA isolation and interrupt isolation for devices: the required IOMMU, device domains, the invalidation protocol, MSI translation, teardown order. |
| `specs/USER-VIEW-SPEC.md` | The command-line view: namespace layout, POSIX surface, terminal, sessions, login, `/proc`. |
| `specs/SHELL-SPEC.md` | `ish`, the native shell. |

## reference/: the system as it is

Indices and policies that change in place with the code, in the same PR.

| Document | Subject |
|---|---|
| `reference/SYSCALLS.md` | Every syscall: arguments, preconditions, rights, errors. |
| `reference/INVARIANTS.md` | The invariants every change keeps: handles, rights, lock order, memory ownership. |
| `reference/CONCURRENCY.md` | Design principles for locks and waiting: what a new or changed lock, wait or retry has to satisfy. |
| `reference/TESTING.md` | The testing policy: branches, the gates and their budgets, what is not run, where a new test goes. |
| `reference/TEST-TOOLS.md` | Every check: what it is, how to run it, how to replay a failure. |
| `reference/LOCK-ALLOW.md` | The lock allow-list (OD326 (3)): for each class with one instance or a fixed handful, the paths that may take it, and the number of take sites in the source. Checked by `scripts/lock_census.py` on every boot of the harness's main run and in the docs check. |
| `reference/ALLOC-ALLOW.md` | The alloc allow-list (FA2, OD422): the third-party whitelist and each daemon's `or_abort` count; what keeps the daemons' dependency closure free of `alloc`. Checked by `scripts/alloc_check.py` in the commit hook and the feature gate. |
| `reference/LIBOS-ABI.md` | The C ABI of `libos.so` (DL6): the symbol list and its versions, statuses, buffers and ownership, the one start, the private-page budget. |
| `reference/FILE-STATUS.md` | Every status of the file protocol: number, name, meaning, the errno libc gives, and which servers return it (S4-SPEC section 7, OD206). |

## records/: what happened

Append-only: lines are added, never changed or removed (the docs check compares against `origin/main`). A record is
dated; a later record may correct an earlier one, which stays as written.

| Record | What |
|---|---|
| `records/decisions.md` | The OS decision log (OD numbers). |
| `records/done.md` | Every closed work item, one line each (`scripts/work.py done` appends). |
| `records/reviews/` | Independent reviews and their findings (`records/reviews/README.md`). |
| `records/notes/` | Notes left by unattended runs. |
| `records/dynlink-plan.md` | The plan of the `dynlink` epic's libos.so and loader slices (2027-01-02). |
| `records/roadmap-2026-11-18.md` | The old roadmap, frozen when the work queue replaced it: how each slice was built. |
| `records/work-plan-2026-11-17.md` | The work plans of 2026-11-17. |
| `records/testing-2026-11-20.md` | The testing reference as it stood before it became a policy document: measurements, profiles, first findings. |
| `records/UV0-GAP-SURVEY.md`, `records/LIBC-GAPS.md` | The libc gap measurements of 2026-11-15 and 2026-11-17. |
| `records/S9-STEP1-RESULT.md` | The S9 data-path prototype's result. |
| `records/ipc-libc-rationalization-2026-12-14.md` | The IPC and libc rationalization: the proposal and the owner's answers (OD387 to OD399), the basis of the plan that follows. |
| `records/epic-sequence-2026-12-20.md` | The order of the epics from `falloc-core` to the freeze, and why (OD433). |
| `records/spec-drafts-2026-12-20.md` | Draft spec amendments for the `descriptors`, `ipc-kernel`, `sockets` and `signals` epics and the running-program rule, for the owner's review (OD439 to OD442). |
| `records/spec-drafts-2026-12-30-signals.md` | Spec amendments of 2026-12-30 as drafted, approved by the owner: wall-clock timers in the kernel (D41), writable places, and wording the `signals` epic outdated (OD494 to OD496). |
| `records/libc-falloc-plan.md` | The plan of 2027-01-02 for the C library never to abort for want of memory (epic `libc-falloc`, LF0). |
| `records/lock-wait-2026-12-14.md` | The first longest-lock-wait figures per class (LOCKWAIT). |
| `records/S8-FOLLOWUP-SPEC.md`, `records/S9-STEP0-SPEC.md` | Briefs for single slices, as given. |
| `records/SHELL-CORPUS.md` | The design probe that shaped the shell's syntax. |
| `records/review-dispositions-2026-11-18.md` | What became of every review finding (fixed, tracked, or not recorded: T150). |
