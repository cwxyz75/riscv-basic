---
id: Q-AC5-SPECS
kind: decision
title: Spec text that still names the calls AC5 removed (thread_get_sched, object_info, job_info) beyond the approved amendments
area: kernel
horizon: long
refs: [AC5, OD260, KERNEL-V1-SPEC, SCHED-SMP-SPEC, IOMMU-SPEC, S9-SPEC]
---

**What.** AC5 (OD260) replaced `object_info`, `vmo_get_size`, `process_info`, `thread_info`, `job_info` and `thread_get_sched` with
`object_get_info(handle, topic, buffer, size)` and appended the owner-approved amendments (KERNEL-V1-SPEC 3.4 and the 2026-11-25 amendment
~602; SCHED-SMP-SPEC ~815, ~899, ~1019, ~1327; IOMMU-SPEC ~400; NET-SPEC ~617; S9-SPEC ~264-265, ~1075). Building it found more spec text that
names the removed calls, which the approval did not list, so it was left alone (CLAUDE.md: no spec edit without the owner's approval):

- SCHED-SMP-SPEC ~838 ("At every switch, timer event and `thread_get_sched` on a running thread"), ~844 ("`job_info` sums a subtree on
  demand"), ~896 (the Identify row: "`thread_get_sched(0)` -> sched, tid"), ~1017 (`thread_get_sched` (66) in the syscall surface) and ~1306
  (the `thread_get_sched` entry of section 8.4).
- IOMMU-SPEC ~1199 (its own AC3 amendment: "`job_info` reads usage and limit of each as before").
- S9-SPEC ~146 ("`object_info` returns only koid and peer koid") and ~659 ("its koid and peer koid (`object_info`)").

**Options.** (a) Approve one more dated amendment in each of the three specs, in the same words as the approved ones: `thread_get_sched` is the
THREAD topic of `object_get_info` (`base_priority`, `effective_priority`, `sched_flags`, `tid`; handle 0 the caller), `job_info` the JOB
topic, `object_info` HANDLE_BASIC (koid, peer koid, and now the kind and the rights). (b) Leave the text as history: the amendments already
appended say the calls are gone, and SYSCALLS.md is the reference.

**Recommendation.** (a): a reader of SCHED-SMP-SPEC 5.1 or S9-SPEC 3 should not meet a call that no longer exists. It is wording only; no
behaviour depends on it.
