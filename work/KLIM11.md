---
id: KLIM11
kind: slice
title: "The memory-pressure and pager walks visit the jobs that hold such objects, not every job"
area: kernel
horizon: long
complexity: H
change_risk: H
epic: kernel-limits
blocked_by: []
refs: [KLIM0, KLIM1, OD406, OD407, OMM1, CONCURRENCY]
---

**What.** The owner's ruling (2026-12-15), as KLIM10: no scan of the whole job table where an index can say which jobs matter.

**Today** (`kcore/src/job.rs`, `Jobs::pressure_next` and `Jobs::pager_next`; their callers `kcore/src/ipc.rs` (the memory worker's
pressure settle) and `ksys/src/pager.rs` (`next_pagers`: the dead-pager scan after a pager's request channel closes, and the leak
checks)): each job lists its own pressure objects and its own pagers (`pressure_objs`, `pagers` in the job body, under the job's lock).
To find them the walk visits every published job slot, and takes the job's lock to see that the list is empty. KLIM1 bounds a step at
`JOB_WALK_BUDGET` slots with a cursor; the whole pass is still a visit to every job, which grows with the job table.

**The design to settle and build.** An index of the jobs whose list is not empty, kept by the list's own changes: a job joins on its
first insert and leaves on its last removal, and the walks go through the index only. Candidates: a per-kind count in the job head
plus an intrusive list of heads that are non-empty (the head's atomics, as `EXC_CHANNEL` and `with_channel` do today); or a
chunked bitmap of "has pressure objects" and "has pagers" with a summary level, so that a walk skips empty regions in
words (as KLIM7's swap bitmap does). Choose by CONCURRENCY.md and say why in the PR: the index is read by a walker that holds
no lock and is changed under the job's lock, so the walker may see a stale name and must recheck under the job's lock (as it does today).
The cost of a pass must follow the number of jobs that hold such objects, not the number of jobs.

**Acceptance check (written first).** Host: over 10,000 jobs of which 3 hold a pressure object, a full `pressure_next` pass visits
3 jobs (a counter); same for pagers; a job that adds and removes its last object races a walk under loom or shuttle, with a control
that fails when the removal does not leave the index (a walker that retains a job with an empty list is the failure to catch). Suite:
the existing pressure and dead-pager tests pass unchanged.

**Review and gates.** Fable (kernel, locks); lock census: yes. A new lock class is a decision for the owner, not an addition here.
