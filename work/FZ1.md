---
id: FZ1
kind: slice
title: The freeze: the last review, three green soak and long runs started by the owner, the declaration
area: kernel
horizon: long
blocked_by: [DL0, LF0, LF9]
refs: [KERNEL-V1-SPEC, OD126, AC0]
---

**How.** KERNEL-V1-SPEC section 9. (1) Rewrite `docs/reference/INVARIANTS.md` as the invariants in force (the "planned" tables fold into the main ones; retired rules go) and check `SYSCALLS.md` against `abi-conformance`. (2) A fresh-context Fable review of the whole kernel against `KERNEL-V1-SPEC.md`, `INVARIANTS.md` and `SYSCALLS.md`, recorded in `docs/records/reviews/`; every finding is fixed or becomes a work item with a risk. (3) No open item of risk H in areas `kernel`, `sched`, `security`. (4) Ask the owner for the runs: the soak tier and tier 3 green on three consecutive owner-started runs on the commit range that ends at the freeze (a failing run restarts the count after the fix). The builder does not start them (OD142). (5) Record the benchmark and scaling numbers of that commit in `TESTING.md` as the v1 baseline. (6) Append the decision "the kernel is v1 and frozen" to `docs/records/decisions.md` with the commit, and a release note in `docs/records/notes/`. After it, the old work plan (retired 2026-11-25; git history) starts again with the follow-on work.

**Acceptance.** The six conditions, each with its evidence linked in the decision row.

**Review.** This item is the review. **Stop here and report to the owner** before starting the follow-on work.

**2026-12-04 (the IPC and synchronisation program, OD275).** The owner answered Q-ASFREEZE with (a) and put all five kernel epics of the program before the freeze: `as-scale` (T335), `kernel-scans` (KSC0), `wake-observers` (WOB0), `obj-split` (OSP0) and `ipc-fast` (IPF0). Each epic's manager removes its umbrella from `blocked_by` when the epic lands.

**2026-12-06 (OD312).** Three more kernel epics come before the freeze: `ledger-scale` (LGS0), `mem-locks` (MLK0) and `thread-tables` (TTB0), between `obj-split` and `ipc-fast`.

**2026-12-15 (OD406, OD407).** The kernel-limits epic (KLIM0) and the tidy items T360, T361 and T364 come before the freeze; each is removed from `blocked_by` when it closes. T362 (priority-donation chains stop at 8 hops) blocks the freeze only if the freeze is to certify priority inheritance for any service graph; if it does, add it here.

**2026-12-20 (OD433).** The freeze waits for the umbrellas of `streams`, `descriptors`, `ipc-kernel`, `sockets`, `signals` and `dynlink`. OD387 already put the kernel parts and signals before it, but only T364 was a blocker here; the user-space epics come before it too, because they are the first users of the new calls. T364 is replaced by IPK1 to IPK5.

**2027-01-02 (OD522, OD524).** The `libc-falloc` epic (LF0) comes before the freeze, and so does taking every test hook out of the release `libos.so` (LF9, in that epic). Each is removed from `blocked_by` when it closes.
