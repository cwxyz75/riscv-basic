---
id: HR2
kind: slice
title: "A thread is charged at its creation for the section it can hold"
area: kernel
horizon: near
complexity: M
change_risk: M
epic: held-section
blocked_by: [HR1]
refs: [OD499, OD135, T294, KERNEL-V1-SPEC]
---

**Why.** A thread preempted inside a call keeps its hart's section until it runs again, and no job pays for it. After HR1 a section
has a fixed size, so it can be charged in advance. The owner chose to charge each thread at its creation (OD499, option (a)).

**Acceptance check, written and watched failing first.** In a job whose kernel-bytes limit admits N threads by today's figure, fewer
are admitted, by the amount the section adds; the refusal is QUOTA at `thread_spawn` and `process_start`; no later call of an admitted
thread is refused for the section; and after the threads end, the job's kernel bytes are back where they were.

**What is done.**
- **What is charged:** the heap a fitted section holds after HR1, as the allocator charges it (about 12.5 KiB from the types; a host
  test holds the constant against the measured heap), as kernel bytes, with the thread, in the same charge as its record
  (`ksys::charge_thread_sized`). Kernel threads are not charged, as now.
- **Where it is credited:** where the record's is (`credit_thread`), once, when the thread ends; on a refused or failed spawn too.
- **What `job_info` shows:** no new field. The JOB topic's kernel bytes include it from the thread's creation, whether or not the
  thread ever holds a section. The per-hart spare sections stay the system's.
- **Check before charging one:** that no thread can hold two sections at once (HR1 removes the pager-end close's case). If one can,
  stop and report it: one charge would not cover it.
- **Thread limits.** A thread costs its job about 24 KiB of kernel bytes today (record, kernel stack, object) and about 36.5 KiB
  after, so a kernel-bytes limit, the derived default included, admits about a third fewer. The backstop (RAM / 64 KiB threads) does
  not change. Update the tests that compute a thread's cost or set a limit by it (`ksys/tests/spawn_calls.rs`,
  `ksys/tests/record_bytes.rs`, the suite's `kernel_records_are_charged_for_what_they_hold` and the job-limit tests near it), and
  the reference documents that state what a thread is charged. The PR reports how many threads the default limits admit before and
  after, for `init`'s jobs too.

**Spec sentences.** None was found that becomes false. KERNEL-V1-SPEC 4.7 already says "Every byte of kernel memory a job causes is
charged to it". One becomes incomplete, in the 2026-12 amendment on waits: "A thread is made with everything it needs to wait: its
wait record, a section for the call it sleeps in, and room to keep four calls. These are charged to the job that pays for the thread".
If an addition is wanted, for example "A thread is also charged for the section a call of its own holds while it runs.", **the owner
sees the wording first**; no spec is edited without that.
