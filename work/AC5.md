---
id: AC5
kind: slice
title: One introspection call, object_get_info(handle, topic, buffer, size); object_info, vmo_get_size, process_info, thread_info, job_info and thread_get_sched go
area: kernel
horizon: near
complexity: M
change_risk: M
epic: abi-coherence
blocked_by: [AC4]
refs: [AC0, AC2, AC3, KERNEL-V1-SPEC, SCHED-SMP-SPEC, docs/prompts/abi-coherence.md]
---

**What.** Reading an object's properties takes a different call per kind, each with its own rights rule. `object_info(handle)`
returns the koid and the peer's koid and needs no right. `vmo_get_size` needs no right. `process_info(which)`, `thread_info(which)`
and `job_info(which)` (16 selectors) need INSPECT. `thread_get_sched` returns packed priorities and the tid.

**Why.** Zircon's `object_get_info`: one call, one rights rule, one test pattern, topics per kind. A topic's record grows the
way AC3's records do.

**Proper fix (Q7 as changed by the owner, 2026-12-03).**
1. **The call.** `object_get_info(handle, topic, buffer, size) -> status, actual, avail`.
   - The kernel builds the topic's record and writes `min(size, record)` bytes. `actual` is the bytes written, `avail` the record's size.
   - A shorter buffer gets a prefix. This is AC3's convention in the other direction: an older program reads the fields it knows.
   - An unknown topic is INVALID_ARGS, a topic of another kind WRONG_TYPE, and a bad pointer INVALID_ARGS with nothing written.
   - The record is built before the copy. A copy that fails reports OD161's status.
2. **Rights.** HANDLE_BASIC needs no right; every other topic needs INSPECT (AC2 put INSPECT in the defaults).
3. **Topics.**
   - HANDLE_BASIC (any kind): koid, peer koid (0 for none), kind, and the handle's rights.
   - VMO: size, flags, and the pages committed if cheap to read (say which).
   - PROCESS: state, exit code (when ended), CPU nanoseconds.
   - THREAD: state, exit code, CPU nanoseconds, tid, base and effective priority and flags (all of `thread_get_sched`).
     **Handle 0 names the calling thread** for this topic, as `thread_info` and `thread_get_sched` allow today (libc's
     `CLOCK_THREAD_CPUTIME_ID` needs it; no right, as now).
   - JOB: every `job_info` selector as one record (usage and limit of each resource, scheduling limits, processors, real-time and CPU
     time, region and I/O limits, large pages, NONPAGED, the creation policy). Gathering it must stay within AC6's bound (it is a
     fixed set of counters; the subtree sums `job_info` does are named and bounded there).
   - Add a topic for any other kind only if a caller needs it now.
4. **Removed:** `object_info`, `vmo_get_size`, `process_info`, `thread_info`, `job_info` and `thread_get_sched` are deleted,
   with no stub and their numbers free.
   - **Migration (chosen for the smaller PR):** the system library exports only `object_get_info`. `rt::sys` and libc keep small typed
     helpers over it where callers use the old shape (for example `rt::sys::vmo_size(h)`, `job_usage(h, Resource::Pages)`).
     Callers whose helper names change are updated in this PR.
   - `process_map_info` (a cursor over regions), `hart_info` (on the root resource), `object_signals` and `debug_stat` stay.
5. **Docs, in place.** SYSCALLS: the new entry with every topic's layout; the six entries go; the jobs section's
   selector list becomes the JOB topic's fields. INVARIANTS has no info rule today: add "reading an object's properties needs
   INSPECT, except HANDLE_BASIC" to the handle table. `syscall-tests.tsv` regenerated; `abi_conformance.rs` gets one loop over
   (kind, topic) with the same checks for each. ABI version bumped.
6. **Decision log.** An OD entry: the call, the topics, the rights rule and the migration.

**Acceptance, written first.**
- Host: `ksys/tests/info_calls.rs`. For every (kind, topic): the record's fields against the object's state, INSPECT needed (and
  not for HANDLE_BASIC), WRONG_TYPE for a topic of another kind, INVALID_ARGS for an unknown topic, a short buffer gets a prefix with
  `avail` exact, a bad pointer writes nothing, and handle 0 works only for THREAD.
- Suite: `object_get_info_topics`. The old per-call tests (`object_info_names_objects_and_peers`, the `process_info`, `thread_info` and
  `job_info` tests, the `vmo_get_size` uses, the CPU-time tests) move to it and keep their assertions.
- `abi-conformance`: the loop.
- **Mutation check, by hand:** let a JOB topic read skip the INSPECT check; the host table fails.
- **Approved spec amendment to append in this PR (owner-approved 2026-12-03), dated, at the end:** KERNEL-V1-SPEC 3.4. CPU time
  is readable for a thread, a process and a job through `object_get_info` (topics THREAD, PROCESS, JOB); `thread_info`, `process_info`
  and `job_info` are gone.
- **Also approved (owner, 2026-12-03), appended as dated amendments in this PR, naming the JOB, THREAD or PROCESS topic of
  `object_get_info` in place of the old calls:**
  - SCHED-SMP-SPEC line ~815 ("readable by `job_info`"), line ~899 (join: "then `thread_info`"), and lines ~1019 and ~1327 (`job_info` selectors);
  - IOMMU-SPEC line ~400 and KERNEL-V1-SPEC's 2026-11-25 amendment line ~602 ("two `job_info` selectors");
  - NET-SPEC line ~617 (N3's check names `process_info`);
  - S9-SPEC lines ~264-265 and ~1075 (`job_info(client, 5)`).
- SYSCALLS.md "Design principles": P7's status line becomes "holds".

**Risk.** Mostly mechanical. The risk is in the JOB topic's gathering under the ledger's lock (J-rows; read `settle` before it,
as `job_info` does). Invariants: H5 (no identity: handle 0 is the caller's own thread only), J1 (reading charges nothing).
