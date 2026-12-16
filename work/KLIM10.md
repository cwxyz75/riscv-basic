---
id: KLIM10
kind: slice
title: "Closing a job's exception channel finds its job by lookup, not by scanning the job table"
area: kernel
horizon: long
complexity: M
change_risk: H
epic: kernel-limits
blocked_by: []
refs: [KLIM0, KLIM1, OD406, OD407, JBO2, CONCURRENCY]
---

**What.** The owner's ruling (2026-12-15), raised while reviewing KLIM1: a scan of every job slot, however it is chopped into steps,
costs time in proportion to the number of jobs, and the job table is bounded only by RAM. Where a lookup is possible, it replaces the scan.

**Today** (`ksys/src/exception.rs`, `reap_closed_job_channels`; `kcore/src/jobhead.rs`, `next_with_channel`, `with_channels`):
when the user end of a job's exception channel closes, the registry counts it (`dead_peers_take(CLOSE_JOB_EXC)`), and the reap looks at
every job head that says it has a channel (`EXC_CHANNEL`) until it finds the closed ones. That is a reverse lookup, "which job owns this
dead peer", answered by a scan. KLIM1 gave the scan a step budget and a cursor; the whole pass is still one visit to every slot.

**The design to settle and build.** The close already knows which channel end died; make it name the job: either the channel end's
record carries its job (the charge is already there), or the close pushes the job onto a per-purpose list (a lock-free stack drained by
the reap, as KLIM1's unlink stack is). The reap then costs the number of closes, not the number of jobs. `with_channels` and
`next_with_channel` stay only for audits and `#[cfg(test)]`, or go. Read `docs/reference/CONCURRENCY.md` first: the close runs where
nothing may be refused and no list may be made, so the list must be intrusive or preallocated with the object.

**Acceptance check (written first).** Host: a reap after one close over 10,000 jobs with channels looks at one job (a counter of heads
visited, or a model); a close racing a job's destruction loses none and retains none (loom or shuttle, with a control that fails when
the lookup skips the generation check). Suite: the existing exception-channel close tests pass; one new test closes the channel of
the last of many jobs and sees it reaped.

**Review and gates.** Fable (kernel, locks). Lock census: yes if a lock is taken or moved.
