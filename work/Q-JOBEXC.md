---
id: Q-JOBEXC
kind: decision
title: "Whose lock guards a job's exception channel: SCHED-SMP-SPEC amendment 2026-12-06 (e) says its own object's, but a job outlives its job objects"
area: sched
horizon: long
refs: [OSP5, OD316, OD323, OD313, EX2, KSC4, SCHED-SMP-SPEC]
---

**Question.** SCHED-SMP-SPEC's amendment of 2026-12-06 (e) and OD316 say job exception channels are "under their own objects'
locks", and OSP5 item 4 says KSC4's exception records live "in the object they are about, under its lock". A job is not one
object: several job objects (handles made by `job_create` and by duplication across processes, the loader's) can name one
`JobId`, and the job's exception channel (EX2) outlives any one of them. OSP5 put the kernel's end of the channel in the job
ledger beside the job's record (`Jobs::exc`), under `JOBS` until ledger-scale gives each job its own lock (OD313), and read the
amendment that way (OD323 (4)).

**Options.** (a) Accept the reading: the job's ledger entry is "its own object", and the end moves under the per-job lock when
`ledger-scale` lands; amend the spec's wording. (b) Make the job object unique per job (one kernel object, every handle a handle to
it), so the end can live in it under its `OBJ`. (c) Something else the owner prefers.

**Why it matters.** Until it is settled the exception-delivery path (`ksys::exception::level_channel`) reads the end under `JOBS`,
a single-instance lock, which OD312's rule (no single-instance lock on a hot path) permits only until ledger-scale.

Found while building OSP5 (engineer, 2026-12-07).
