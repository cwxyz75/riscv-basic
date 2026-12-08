---
id: JBO2
kind: slice
title: "ledger-scale J2: the job's exception channel end in the job object, under its OBJ; Jobs::exc and exc_count deleted; delivery and spawns read the job heads with no ledger take"
area: kernel
horizon: long
complexity: M
change_risk: M
epic: ledger-scale
blocked_by: [JBO1]
refs: [LGS0, LGS3, JBO1, Q-JOBEXC, OD316, OD323, EX2, KSC4, T257, OW1, SCHED-SMP-SPEC, OLF2, OLF4, ORG1]
---

**What.** SCHED-SMP-SPEC amendment 2026-12-06 (e): "job exception channels are under their own objects' locks"; OD316. With JBO1 a job is one object,
so the kernel's end of the job's exception channel (EX2) moves from the ledger (`Jobs::exc`, `kcore/src/job.rs:422`, read under `JOBS`, OD323 (4))
into that object. This answers Q-JOBEXC (close it in this PR with the OD row).

## Today (read from the code)

- `Jobs::exc` (a `ChunkVec<Option<Handle>>` beside the records, a handle in the kernel's table) with `exc_count` (`:459`), `exc_channel` (`:1220`),
  `set_exc_channel` (`:1228`), `any_exc_channel` (`:1246`), `exc_channels` (`:1252`); `release` asserts a freed job has none (`:1133`): the channel is
  charged to the job and holds a use of its record.
- Readers under `JOBS`: `next_level` (`ksys/src/exception.rs:41`, the parent), `level_channel` (`:80`, every fault, each job level), `levels`
  (`:260`, every `thread_spawn` and `process_start` in a covered process, and the channel calls' `cover`, one take for the whole ancestor walk),
  `exc_of` (`:920`), `job_channels`/`closed_channel_of`/`next_closed_job` (`:1083`-`:1150`, the KSC4 reap and its scan), the stall report
  (`kernel/src/user/mod.rs:816`). Writers: `exc_make` (`:959`) and `reap_closed_job_channels` (`:1151`).

## The design

**1. The end lives in the object.** `JobObj` gains `exc: Option<Handle>` (the kernel end, a handle in the kernel's table as today, so the KSC4
close watch, `channel_peer_closed` and the send path are unchanged). It is under the job object's `OBJ`. Allocates nothing (KT9: a field).
The channel stays charged to the job (its record use, as today).

**2. A lock-free mirror in the job head (JBO1's table): `exc_state: AtomicU64`.** Bit 0: the job has a channel. Bits 1-63 are reserved for OLF4's
install serial (`exc_installing`). Written only under the job object's `OBJ`, in the same take that changes `exc` (`Release`); read with no lock
(`Acquire`). A machine-wide `JobHeads::with_channel: AtomicUsize` replaces `exc_count` (incremented and decremented in those takes; `Relaxed`
except the fault path's read, `Acquire`): a fault and a spawn skip the job walk when it is 0, as `any_exc_channel` does now.

**3. Who takes what.**
- **Delivery** (`next_level`, `level_channel`): the parent is `head.parent` and the object `head.obj` (no lock; the faulting process keeps the chain
  of objects alive, JBO1's reader rule). A level with bit 0 clear is skipped with no lock. Otherwise one take of that job object's `OBJ` to copy `exc`
  out, let go, then the channel's `OBJ` (`channel_peer_closed`, the send). `next_level` and `level_channel` lose their `jobs` parameter (the compiler
  proves no ledger take). One job object at a time; never two.
- **`levels`** (spawns, `process_start`, `cover`): bit 0 of each ancestor's `exc_state`, no lock at all. So a `thread_spawn` in a covered process takes
  no job object's lock and no ledger lock for the count (the root job's object is not taken by a steady-state spawn even when root has a channel).
- **`exc_of`**: the target job's object is the handle's object: `exc` read under its `OBJ` (the call already resolved it).
- **`exc_make`** (administrative, owner answer 2): the old end is read and the new one stored in one take of the job object's `OBJ`
  (`ipc::job_set_exc(reg, obj, new) -> old`), bit 0 and the count with it; the old end closed after it is let go (as now). `watch_job_end`'s tag stays
  the job's index (`CLOSE_JOB_EXC`, `u64::from(job.index())`).
- **The reap** (`reap_closed_job_channels`, `next_closed_job`, `closed_channel_of`): tag -> `JobId` -> the head's `obj` read **under the ledger lock**
  (the reaper holds no handle; JBO1's scan rule), then the object's `OBJ`: if its `exc` is the end whose peer closed, take it out (bit 0 and the count
  cleared in that take), let go, close it (`close_bounded`, as now). A stale tag (the job gone or its channel replaced) finds nothing.
  `closed_job_channels_scan` and the stall report walk the heads by index (`with_channel > 0` first), each `obj` read under the ledger lock and the
  object under its `OBJ`, one job at a time.
- **The object's destruction** (JBO1 4 (a)): its `exc`, if any, is taken out with the body (the destroyer owns the dead body; bit 0 and the count are
  cleared in the same step, before 4 (b) clears the head's `obj`) and closed by the destroyer after the arm's other steps (`ktable.close_bounded`). So the job's channel lives exactly as long as the job's object:
  while a handle, a process of the job or a live child job object holds it.

**4. Deleted:** `Jobs::exc`, `exc_count`, `exc_channel`, `set_exc_channel`, `any_exc_channel`, `exc_channels`, the `release` assertion (a record can
no longer hold an end), `free_slot`'s push of `exc`.

## Locks

- No new class. The job object's `OBJ` (per object) guards `exc`; `exc_state` and `with_channel` are atomics written under it. Order: the job
  object's `OBJ`, let go, then the channel's `OBJ` (never both: two objects not orderable by role, and none is needed); the ledger lock is taken
  only by the reap's and the scans' head reads, never with an `OBJ` held. Nothing in IRQ context.
- **Per call or event:** a fault: per job level with a channel, one job-object `OBJ` take (0 when no job has a channel); a spawn: none; the channel
  calls (administrative): one take of the target job object plus today's channel takes; a reap: one ledger read and one `OBJ` per closed end.
- **Two-step pairs.** LA6 **P25** (`job_exception_channel` against `thread_spawn`): unchanged here (still under `OBJ0`); OLF4 closes it with the
  install serial in `exc_state`'s upper bits, read lock-free by spawns (its replacement text in NOTES (e)). LA3 **U7** (the job records' exception
  channel, `JOBS`-guarded): gone; the end is the object's. The check-then-act of the reap ("peer closed" then "take out"): closed by comparing the
  end inside the take (a replaced end is not taken).

**Allow-list.** `JOBS` loses its takes from the exception paths (delivery, `levels`, the channel calls, the reap), but each of those paths keeps
other `JOBS` takes (charges, the room's refill) until LGS3, so no row leaves in this PR; LGS3 removes all 92. No `OBJ0` row changes (the channel
calls keep `OBJ0` until OLF4).

## Docs in place

- `docs/reference/INVARIANTS.md` OW1: "A job's exception channel end is in the job's ledger ... under `JOBS` ... because a job outlives the job
  objects that name it ..." becomes "A job's exception channel end is in the job's object (`ipc::JobObj::exc`, one object per job, J11), under its
  `OBJ`, with a lock-free mirror bit in the job head (`kcore::jobhead`) that a spawn reads; the reap takes the end out under the object's `OBJ` and
  closes it after; the object's destruction closes it."
- `docs/reference/SYSCALLS.md` (exceptions): "The kernel's end of a job's channel is released when its user end is closed (at that handle close or at
  that process's end)" gains ", or when the job's object goes (no handle to the job, no process in it and no job below it with its object: nothing
  can fault into it any more)".

## Acceptance, written first

- Host, `ksys/tests/exception_calls.rs`: `a_job_s_exception_channel_end_is_the_job_s_own_state` becomes `a_job_s_exception_channel_end_is_in_its_object`
  (the end is `JobObj::exc`, `exc_state` bit 0 is set, `with_channel` counts it); new `a_job_channel_outlives_the_job_handles` (J with a channel and
  a process, every J handle closed, the process faults: the message arrives on J's channel; the process ends: the user end reads PEER_CLOSED, the
  channel's charge is back, the record goes); new `a_closed_job_channel_is_reaped_from_its_object` (the KSC4 tag path and the scan path find it; a
  replaced end is not taken). Negative controls: JBO1 without the structure reference (the first new test's message is lost); a reap that takes the
  end without comparing it (takes a replacement).
- Host, `ksys/tests/allocfail.rs`: `job_channel_reaped`, `exception_delivered_to_the_job`, `exception_resume_next_to_the_job` unchanged and still
  allocation-free; new scenario `job_object_destroyed_with_channel` (no allocation).
- Host count: a `thread_spawn` in a process under two jobs with channels takes no job object's lock and no ledger lock for `levels` (a counting
  `Kobjs` wrapper and a counting `JobsAt` in `ksys/tests/exception_calls.rs`; negative control: `levels` reading `exc` under `OBJ`).
- Suite: `next_reaches_the_job_channel_and_closing_the_handle_is_next`, `a_parent_handler_can_kill_a_child_that_took_an_illegal_instruction`,
  `a_process_killed_with_a_pending_exception_leaks_nothing_and_a_closed_channel_is_skipped` stay green; new `a_job_channel_outlives_the_job_handles`
  (as the host test, on the machine).

**Review.** **Fable**, in this PR. **PR.** One PR into `epic/ledger-scale`.

(blocks: LGS3)
