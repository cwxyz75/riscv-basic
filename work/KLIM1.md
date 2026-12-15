---
id: KLIM1
kind: slice
title: "The job table grows: chunked job slots, a child list under the parent's lock with the collector's unlink, depth 16; no MAX_JOBS"
area: kernel
horizon: long
complexity: H
change_risk: H
epic: kernel-limits
blocked_by: [KLIM9]
refs: [KLIM0, OD406, OD407, OD313, OD336, OD342, LGS3, JBO1, KSC6, OD297, SCHED-SMP-SPEC, KERNEL-V1-SPEC, KW1, docs/reference/CONCURRENCY.md]
---

**What.** Jobs are no longer limited to 256. The job table grows in chunks that never move, up to the objects backstop (RAM/4096,
since every job is an object). The tree is at most 16 deep, the figure SCHED-SMP-SPEC 3.11 already states (OD407 (1)). Read
`docs/reference/CONCURRENCY.md` before starting: this ticket changes locks and lock-free readers.

## Today

`MAX_JOBS = 256` (`kcore/src/job.rs:20`) sizes or shapes everything below.

**The ledger.**
- `Ledger { recs: Vec<Rec> }` is filled to `config.jobs` at construction (`kcore/src/ledger.rs:395-404`), with
  `Config::KERNEL.jobs = MAX_JOBS` (`:75-80`).
- Records are read with no lock, by index.
- A stock cell's word has a 29-bit job field, `NO_JOB = 2^29-1` (`:156-165`); the `const _` at `:165` ties it to `MAX_JOBS`.

**The tree's per-slot tables** (`kcore/src/job.rs:549-563`), all made full in `Jobs::with_parts` (`:755-794`):
- `hot: Vec<Hot>`;
- `claimed: Vec<AtomicU64>`, a bitmap that `claim_slot` scans linearly (`:1187-1209`);
- `heads: JobHeads`, from `JobHeads::with_slots(MAX_JOBS)` (`kcore/src/jobhead.rs:106-120`);
- the locks, through `JobLocks::slots()` (`job.rs:410`): the kernel's `KernelJobLocks { Box<[Spin]> }` of `MAX_JOBS`, class `Job`,
  instance = the index (`kernel/src/kmem.rs:1081-1084, 1620-1624`), and the host's `StdJobLocks` (`kcore/src/stdcells.rs:493-495`).

**A job's child set** is a bitmap, `children: [AtomicU64; CHILD_WORDS]` with `CHILD_WORDS = MAX_JOBS/64` (`job.rs:435-498`).
- It is set under the parent's lock.
- It is cleared **with no lock** in `free_record`, because the last release "may come under any lock, FRAME too" (`job.rs:1315-1360`).
- Since a slot can be reused at once, `retain_child_from` checks the bit again after the retain (`:468-485`), and the fault feature
  `fault-job-walk-no-recheck` tests that check.

**CPU accounting.**
- `JobSchedTable.recs` has `MAX_JOBS` records (`kcore/src/jobsched.rs:43`).
- The thread tag is `gen(24) << 8 | slot(8)` (`:58-66, :80`): an **8-bit slot field**, kept in `ThreadSched.job: u32`
  (`kcore/src/sched2.rs:129`).

**Other fixed sizes and bounds.**
- `static JOB_TAKES: [AtomicU64; MAX_JOBS]` (`kernel/src/kmem.rs:1088-1110`), read by `debug_stat` 355.
- Walks bounded by `MAX_JOBS` or `slots()`:
  - `kcore/src/ipc.rs:5322` (`steps > MAX_JOBS`);
  - in `job.rs`: `for_each_live` (`:1166`), `:1177`, `pressure_next` (`:1417`), `pager_next` (`:1487`), `walk_up` (`:1576`),
    `is_within` (`:1646`), `:1663`;
  - in `jobhead.rs:386-422`: `with_channels`, `next_with_channel`, `held_objects`;
  - `ksys/src/collect.rs:55`: the sweep walks every head in one step.
- **The depth is unbounded in code.** SCHED-SMP-SPEC 3.11 (`:472-474`) caps it at 16 ("`job_create` beyond it is NO_MEMORY"), but
  nothing enforces it, and every charge walks the ancestors (`ledger.rs:44`).
- A job object pays 0 record bytes (`kcore/src/ipc.rs:1102-1109`).

**Tests and docs that pin the figure.**
- `kcore/tests/quota_split.rs:14,64-67`
- `kcore/tests/ledger_model.rs:17,164,358`
- `kcore/src/job.rs:2493-2498`
- `ksys/tests/allocfail.rs:369`
- the suite comment at `init/src/bin/suite.rs:54255` ("the ledger holds 256 jobs at once")
- SYSCALLS.md `:423` (KW1: "the jobs a tree may hold (`MAX_JOBS`)")
- SYSCALLS.md `:1423` (`job_create`: "NO_MEMORY (object cap, 256 jobs exist, …")

## The design

### 1. A chunked slot directory that never moves

This is the pattern of `klock::iodir` and `klock::famtab`.

**The kcore trait.** Add `JobDir` to `kcore/src/job.rs`, shaped like `iodomain::DomDir` (`kcore/src/iodomain.rs:1466`):
- `fn slot(&self, i: u32) -> Option<&JobSlot>`;
- `fn take(&self) -> Option<u32>`: a free index, growing the directory by one chunk if none is free;
- `fn give(&self, i: u32)`;
- `fn published(&self) -> u32`: the slots made so far, the high-water mark;
- `fn locks(&self, i: u32, f: &mut dyn FnMut(&mut JobBody))`: this replaces `JobLocks::with`.

**One record per slot.** `JobSlot` (in `kcore`) holds the ledger's `Rec`, the `Hot` words, the `JobHead`, the `JobSched` record and a
`takes: AtomicU64`.
- The kernel's chunk also holds each slot's `Spin<JobBody>` (class `Job`, instance = the index), next to its `JobSlot`.
- `Ledger`, `JobHeads` and `JobSchedTable` stop owning their `Vec`s. Each holds an `Arc<dyn JobDir>` and reaches its part through
  `slot(i)`. One publish per chunk then covers every table; five parallel tables would need five.

**The kernel's directory**, `klock/src/jobdir.rs`, modelled on `klock/src/iodir.rs`:
- **Top array.** Sized at boot to `ceil(min(objects_backstop, NO_JOB - 1) / 64)` words (`Backstops::for_ram`, `kcore/src/limits.rs`;
  4 GiB of RAM is 2^20 slots and a 128 KiB top array). It is made in `kmem` where `KernelJobLocks` is made today (`:1620`).
- **Chunks.** A chunk is 64 slots. It is stored once with `Release` and never freed.
- **Free slots.** They are a `klock::slotpool::SlotPool` with `PoolConfig::KERNEL`, as `famtab` uses it (`klock/src/famtab.rs:268`).
  Its existing classes are `SlotList`, and `SlotGrow` for growth, which runs `make_chunk`, so there is no new lock class.
- **The ceiling.** It is the objects backstop, clamped to 2^29-2 by the stock cells' encoding: a RAM-derived ceiling, not a figure of
  its own.

**The host's directory**, `kcore::job::HostJobDir` under `std-cells`: `std::sync::OnceLock` chunks of 64 and a `Mutex<Vec<u32>>` free
list. Under loom and shuttle it has a fixed capacity of 8 (what `HOST_JOBS` is today).

**What goes and what stays.**
- `JOB_TAKES` moves into `JobSlot::takes`; `debug_stat` 355 reads `slot(i).takes`.
- Delete `MAX_JOBS`, `HOST_JOBS`, `CHILD_WORDS`, `claimed`, `claim_slot`/`free_slot` and `JobLocks::slots`.
- `JobError::TooManyJobs` stays, meaning "no free slot and the directory is full, or no chunk could be made". It still maps to
  NO_MEMORY.
- The ledger's `const _` assert becomes a boot check: the directory's capacity is below `NO_JOB`.

### 2. The child set: a list under the parent's lock, unlinked by the collector

**The list.** `JobBody` gains `children: fmap::FSet<u32>`, changed only under the parent's `JOB` lock.
- `create` makes room first, under the parent's lock (`FSet::reserve`, as `reserve_member` does at `job.rs:1365`). A refusal is
  NO_MEMORY with nothing changed.
- It then inserts in the take that already stores the child's first use (`job.rs:1263-1272`).

**`free_record`** keeps its lock-free work exactly as now:
- credit the parent's chain one job (`Ledger::free`);
- reset the hot words;
- decrement `live`.

It **no longer** gives the slot back and **no longer** releases the parent's use. Instead it pushes the slot onto the **unlink stack**:
a Treiber stack of indices, linked through a new `Hot::unlink_next: AtomicU32`, whose head is in `Tree`.

**The one consumer is the background collector thread** (`kernel/src/user/collector.rs`, KSC6). On each pass it calls the new
`Jobs::unlink_pending(budget: usize)`, with a budget of 256:
- It takes the **whole** stack with one `swap(EMPTY)`. A single consumer that takes everything at once has no ABA problem.
- For each slot, with a preemption point between slots (the collector's own), it:
  1. takes the parent's `JOB` lock;
  2. calls `children.remove(&i)` (removal never allocates);
  3. lets the lock go;
  4. calls `dir.give(i)`;
  5. calls `release(parent)`. This may free the parent, which pushes it onto the stack for a later pass.
- Entries past the budget go back onto the stack, one compare-and-swap each. That is safe because nobody else pops.
- Host tests call `unlink_pending(usize::MAX)` where they need a slot back. `release` still frees the record at once, so tests that
  count `live()` do not change.

**What this buys.**
- A slot is never reused while it is still in its old parent's set. So the re-check after the retain (`job.rs:468-485`) and the
  feature `fault-job-walk-no-recheck` are deleted.
- `retain_child_from(from)` becomes: under the parent's lock, take the next entry above `from` in `children`, `try_retain` it, and skip
  it if its `uses` is 0.
- `childless()` becomes `children.is_empty()` under the lock (a debug check).

**When the pool is empty.** If `create` finds no free slot and the directory is full, it answers NO_MEMORY at once (KERNEL-V1-SPEC,
the amendment of 2026-12-05 (second); T354: a call does not wait). It also sets the collector's "pass asked" flag, the same trigger
`room_restart` uses for an object creation near the cap (OD297). Freed slots come back on the collector's next pass.

### 3. A depth cap of 16

- `Hot` gains `depth: u8`, written in `create_in` as `parent.depth + 1`. The root is level 1.
- A job that would be the 17th level is refused: if the parent's depth is already 16, `create` answers NO_MEMORY (SCHED-SMP-SPEC 3.11's
  status). So 15 jobs may stand in a chain below the root, and the 16th below it is refused. The refusal goes through a new
  `JobError::TooDeep` that maps to NO_MEMORY.
- The JOB topic's `depth` word (KLIM9) now reads `Hot::depth`, in place of KLIM9's walk of the parents.
- The constant is `JOB_DEPTH_MAX = 16`. It replaces each `slots()` or `MAX_JOBS` bound on an ancestor walk: the ledger's charge,
  `ipc.rs:5322`, `is_within`, `walk_up`, `job.rs:1663`, and the NONPAGED walk (`:1719`).

### 4. Walks over every slot

Each walk visits `0..dir.published()`, never the RAM-derived maximum. Each walk that runs in one section gets a **budget of 256 slots
a step**, and keeps the cursor it already has:
- `pressure_next` and `pager_next` count the slots they visit as well as the objects they copy, and return when either runs out.
- `next_with_channel` gains the budget; it already has a cursor.
- `held_objects` becomes a cursor walk driven by the sweep's `root_slot` cursor (`ksys/src/collect.rs:40-60`), 256 heads a slice,
  like the tables.
- `for_each_live` and `with_channels` gain a cursor-and-budget form for every caller in a syscall or the fault path. The whole-table
  form stays only for audits and `#[cfg(test)]`. The PR description lists every caller and the form it uses.

KW1's wording in SYSCALLS.md (`:423`) changes from "the jobs a tree may hold (`MAX_JOBS`)" to "the published job slots (at most the
objects backstop, walked 256 a step) and the job depth (16)".

### 5. The CPU accounting tag

- `JobSchedTable::tag` becomes `u64`: `gen(32) << 32 | slot(32)`.
- `ThreadSched.job` becomes `u64` (`kcore/src/sched2.rs:129`, `set_job` at `:999`), 4 bytes more per thread. Check KT13's frame bounds
  on the record.
- `reset` moves the generation on, as now.

### 6. The charge

- Add `JOB_RECORD_BYTES` (`kcore/src/job.rs`):
  `2 × charged_bytes(size_of::<JobSlot>() + KERNEL_JOB_SLOT_EXTRA)` + `fmap::entry_bytes(4)`.
  - The factor of two is because a chunk is made whole, as famtab charges `2 * TABLE_SLOT_BYTES`.
  - The `fmap` entry is the job's place in its parent's `children`.
  - `KERNEL_JOB_SLOT_EXTRA` is the kernel's `Spin<JobBody>`. `kernel/src/kmem.rs` asserts at compile time that its slot fits, as
    `kernel/src/vmofam.rs:85-89` does for families.
- It is charged as `KernelBytes` with the job object: `KObj::Job(_) => JOB_RECORD_BYTES` in `record_bytes` (`kcore/src/ipc.rs:1102`).
  The payer is the creating call's `Payer`, as for every object.
- A chunk stays after its jobs die (the famtab precedent); its memory is the high-water mark of live jobs.

### Why the readers with no lock stay safe

- A reader holds a `JobId` only through a use, a resolved handle or a process (JBO1's reader rule).
- A use exists only for a claimed slot, and a slot's chunk is published (`Release`) before `take` can return its index. So the
  reader's `Acquire` load of the chunk's address sees initialised slots.
- Chunks are never freed.
- Stock cells name a job by index. A dying job's cells are drained in `Ledger::free`, which the deferral leaves unchanged, so no cell
  names a reused slot.

## Steps

1. Acceptance checks.
2. `JobDir`, `JobSlot` and `HostJobDir`; move `Ledger`, `JobHeads` and `JobSchedTable` onto them (mechanical).
3. The child list and the unlink stack.
4. The depth cap.
5. The walk budgets.
6. The tag widening.
7. `klock::jobdir` and the collector's call.
8. `JOB_RECORD_BYTES`.
9. Documents.

## Acceptance check (written first)

**Host, `kcore/tests/job_table_grows.rs`** (new):
- `ten_thousand_jobs`: 10,000 live jobs under the root (fan-out 50, depth 3) with a directory of capacity 16,384. `create` never
  refuses below the capacity. Today it fails with `TooManyJobs` at 256.
- `the_17th_level_is_no_memory`: a chain of 15 jobs below the root (levels 2 to 16) is made, and the 16th `create` below the root (level
  17) is refused with NO_MEMORY. Today the chain
  succeeds.
- `a_slot_is_reused_only_after_unlink`: free a child and `create` again with the pool otherwise empty. A new slot is used; after
  `unlink_pending`, the old slot comes back.
- `walk_budget`: `pressure_next` over 10,000 empty jobs moves its cursor at most 256 slots a call.

**Models.** `kcore/tests/ledger_model.rs` and the job-walk loom and shuttle models gain a case: a walk under the parent's lock races a
child's `free_record` and the unlink. The invariant is that a walk never retains a slot that is not the parent's child.
- Negative control: the feature `fault-job-unlink-early` makes `free_record` give the slot back at once. The model must fail, finding
  a reused slot in the old parent's set.

**Suite** (`init/src/bin/suite.rs`):
- `a_job_tree_of_thousands_is_made_and_freed` (on the default 256 MiB boot, whose process backstop is 256): 2,000 jobs, 100 of them with a
  process. Each job's `debug_stat` 355 takes stay
  its own. Today it fails with NO_MEMORY at 256.
- `job_create_past_depth_16_is_no_memory`: it reads its own job's `depth` word from the JOB topic (KLIM9), so it works from whatever
  job the suite runs in. It makes jobs down to level 16, then checks that the next `job_create` is NO_MEMORY.

## Tests and documents to update in the same PR

- Tests:
  - `kcore/tests/quota_split.rs` and `kcore/tests/ledger_model.rs`, which bound against the directory's capacity;
  - the unit test at `kcore/src/job.rs:2493-2498`;
  - `ksys/tests/allocfail.rs:369`;
  - the suite comment at `:54255`;
  - `ksys/tests/record_bytes.rs` and `kcore/tests/record_bytes.rs`, for the new `JOB_RECORD_BYTES` bound.
- SYSCALLS.md:
  - `:423`, KW1;
  - `:1423`, `job_create`: NO_MEMORY becomes "the job slots are exhausted (at most the objects backstop), or the new job would be the 17th level (the root is level 1)";
  - "Limits" (`:205-216`).
- INVARIANTS:
  - J12 (`:79`): the child set is under the parent's lock, and a freed job is unlinked by the collector before its slot is reused;
  - a new row for the depth cap.
- TEST-TOOLS.md: the host test and the model's control.

## Review and gates

Fable review, in its own PR. Lock census: **yes**. There are new takes of `SlotList`/`SlotGrow` on `job_create`'s path and of `JOB`
from the collector. Run `make os-ktest-4` with `OS_CENSUS_OUT`, then `scripts/lock_census.py check`, and say so in the PR. A checkpoint
smoke follows the merge (KLIM0). Size: 1,600-2,400 lines.
