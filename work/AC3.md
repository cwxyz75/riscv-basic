---
id: AC3
kind: slice
title: Versioned argument records (ptr, size): thread_spawn, process_start, job_create and job_set_limits; the region and I/O limits fold into the limits record
area: kernel
horizon: near
complexity: M
change_risk: M
epic: abi-coherence
blocked_by: [AC2]
refs: [AC0, KERNEL-V1-SPEC, SCHED-SMP-SPEC, IOMMU-SPEC, M6, OD161, T318, docs/prompts/abi-coherence.md]
---

**What.** Calls that take a record have no way to grow it. The job limits record went from 7 to 8 words with an ABI-version bump
(T318). `thread_spawn`'s 64-byte record has a reserved word and no size. `process_start` uses all six registers.
`job_set_region_limit` and `job_set_io_limits` are separate calls that each set one more limit under SET_LIMITS.

**Why.** One convention (Linux `clone3`/`openat2`), decided once: a record can grow without a new call, and an older or shorter
record keeps working.

**Proper fix (Q6 (a), owner 2026-12-03).**
1. **The convention** (SYSCALLS.md, a new subsection of "ABI"):
   - A versioned record is passed as `(ptr, size)`, with `size` in its own register.
   - The kernel copies `min(size, known)` bytes and treats any missing field as zero. **Every field added later is defined so that
     zero is the behaviour from before it existed.**
   - `size` below the first version, or above 4096, is INVALID_ARGS; so is a bad pointer.
   - A non-zero byte past the record the kernel knows is NOT_SUPPORTED.
   - The whole record is copied and checked before any effect (no partial success). The copy follows "Copying from and to user
     memory" (M6) and OD161's status table.
   - A helper does this once: `kcore::usercopy` (for example `read_versioned(ptr, size, min, known)`), `forbid(unsafe_code)`.
2. **Converted calls.**
   - `thread_spawn(process, args, size)`: the reserved word goes; the record is v1.
   - `process_start(process, args, size)`: a record of entry, sp, bootstrap handle (0 with NO_BOOTSTRAP), arg and features.
   - `job_create(parent, limits, size)` and `job_set_limits(job, limits, size)`: the limits record gains the region limit and
     the two I/O limits. Their zero must mean "no limit of its own", as today's calls treat an unset value (check
     `job_set_region_limit` and IOMMU-SPEC 5.3, and choose the encoding that keeps zero equal to "as before").
   - `job_set_region_limit` and `job_set_io_limits` are deleted: no stub, their numbers free (owner, 2026-12-03).
3. **Stay register-only:** `job_set_sched` (three scalars, with clamp semantics of its own), `process_map`, the `pager_*`
   calls, and `channel_call` (a fixed record on a measured hot path; `bench/counts.tsv` must not move for it).
4. **Users.** `rt::sys` and `rt::SpawnArgs`, `rt/src/spawn.rs` and `launch.rs`, libc (`spawn.rs`, `thread.rs`, the fork shim),
   `init`, `suite`, `crash`, `kfuzz` (`kfuzz-gen`'s argument model), `devmgr` and `init.rs` (the I/O limits), and the `ksys` tests.
5. **Docs, in place.** SYSCALLS entries for the four calls and the convention; the two deleted entries go. `syscall-tests.tsv`
   regenerated, `abi_conformance.rs` updated, ABI version bumped.
6. **Decision log.** An OD entry: the convention, the error codes, the calls converted and the calls left register-only.

**Acceptance, written first.**
- Host: `kcore/tests/usercopy_versioned.rs`. It covers a size below the minimum, exactly the minimum, between versions (zero-extended),
  exactly known, longer with a zero tail (accepted), and longer with a non-zero byte at each position (NOT_SUPPORTED). It also covers a
  size over 4096, a bad pointer, and a page boundary inside the record. Every error leaves nothing changed.
- `ksys` tests for each converted call cover the same cases through the call.
- Suite: `versioned_records_accept_short_and_refuse_unknown_tails`, one case per converted call. A job made with the folded
  region and I/O limits enforces them, as the deleted calls' tests did; those tests move to it.
- `abi-conformance` and `syscall-tests.tsv` cover the new rows.
- **Mutation check, by hand:** accept a non-zero tail; the host test fails.
- **Approved spec amendments to append in this PR (owner-approved 2026-12-03), dated, at the end of each spec:**
  - SCHED-SMP-SPEC: `thread_spawn`'s record (the entry around line 1274, "`args` points to a 64-byte record") becomes a versioned
    `(ptr, size)` record under the convention in SYSCALLS.md.
  - IOMMU-SPEC (5.3, `job_set_io_limits`, lines ~399-404, and its mention of `job_set_region_limit`) and KERNEL-V1-SPEC (the
    2026-11-25 amendment's list naming `sys_job_set_io_limits`, line ~600): both limits are fields of the job limits record, set by
    `job_create` and `job_set_limits`.

- SYSCALLS.md "Design principles": P6's status line becomes "holds".

**Other spec text.** None found. `process_start`'s signature is in no spec. T-SPEC line 93 names `job_set_limits`
without a signature and stays true.

**Risk.** Every program start and thread creation goes through the new copy. The suite exercises both at every boot, so a mistake
fails the first test. Invariants: M6, H2 (the bootstrap handle read from memory is validated like any handle argument), J1, PR1.
