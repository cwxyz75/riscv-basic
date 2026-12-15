---
id: KLIM8
kind: slice
title: "The dying-process records are indexed by the address-space cell and sized from the process backstop (a fixed table of 128 panics today)"
area: kernel
horizon: near
complexity: M
change_risk: M
epic: kernel-limits
blocked_by: []
refs: [KLIM0, OD406, OD407, T294, T278, OLF3, T349]
---

**What.** OD407 (8). This is a kernel panic today, so it is the epic's first item.

## Today

**The table of dying processes** (`kernel/src/ledger.rs`):
- `DYING = 128` (`:150`) sizes `D_PID`, `D_ROOT`, `D_CHARGE`, `D_FREEING` and `D_REGIONS` (`:160-166`).
- `dying_begin` (`:169-185`) claims a slot by a linear scan of compare-and-swaps. When all 128 are taken it **panics**:
  "more processes ending than the frame ledger records".
- It is called on every teardown (`kernel/src/user/lifecycle.rs:366`). `dying_end` is called at `:793`. `dying_charge` (`:188`) and the
  other lookups scan by pid.

**Why it panics.** Its comment says "the address-space pool bounds the processes alive", but that pool is sized to the process backstop
(`ksys/src/state.rs:218`), RAM/1 MiB: 4,096 on the 4 GiB boot. A `job_kill` of more than 128 processes whose teardowns overlap panics
the kernel.

**The diagnostic record.** `kernel/src/user/dying.rs:10` sizes `static RECORD` (`:49`) with `SLOTS = 64`. Past it, notes are only
counted (`OVERFLOW`), and the leak report misses processes.

## The design

**The index.** A process takes its address-space cell at creation (`ksys/src/create.rs:356`). The cell goes back at
`lifecycle.rs:553`, after `teardown_credits` (`:545`), which calls `dying_end` (`:793`). So the process holds the cell from creation,
through `dying_begin`, to after `dying_end`. The cell's index is dense, and unique while it is held.
- Expose `AsCell::index() -> usize` (`klock/src/aspool.rs`): the cell's slot in the pool.

**The ledger's table.**
- Replace the five static arrays with one table of `DyingRec { pid, root, charge, freeing, regions }` (atomics), with `pool size`
  entries. It is a `ChunkVec` (HP1), made at boot right after `fill_as_pool`, and kept in a write-once static (`AtomicPtr`, set once in
  `kernel/src/ledger.rs::init` with `Release` and read with `Acquire`, as `kmem`'s `LEDGER`).
- `dying_begin(index, pid, root, (charge, regions))` writes slot `index`. There is no scan and no claim race, since the index is the
  caller's alone. A `debug_assert` checks that the slot is free.
- `dying_charge`, `dying_tables_freeing` and `dying_end` take the index from the process record, from `process.aspace`'s cell, instead
  of scanning by pid.
- The audit walks every slot as it does now (debug only, with the other harts stopped).
- The `panic!` goes.

**`dying.rs`'s `RECORD`.**
- It gets the same size and the same index, from the `Ending` stage on (the process holds its cell from creation).
- The `OVERFLOW` counter and its report line go.
- The kill path (`Ending`) and the teardown note the stage through the cell's index.

## Acceptance check (written first)

**Suite:** `killing_a_job_of_200_processes_tears_them_all_down`.
- It runs on the default boot (`OS_RAM` 256M), where the process backstop is 256.
- Make 200 child processes (more than 128) in one job, each blocked on a wait; `job_kill` the job and wait for NO_PROCESSES.
- Today the overlapping teardowns can take more than 128 slots and panic the kernel.
- Before the fix, run it once by hand at `-smp 4` with `make kquick` and record in the PR whether the panic fired.

**The leak report:** T278's report test is run with more than 64 processes ending at once, and every one is listed.

There is no host test: these are statics of the kernel crate.

## Tests and documents to update in the same PR

- INVARIANTS: the frame ledger's L rows on the dying term (remove the wording "at most 128", if present).
- TEST-TOOLS.md: T278's report, if it is listed there.
- T349 (an L1 break at a teardown) is not fixed by this. The PR says that it changed how the dying table is indexed, so whoever next
  looks at T349 reads the new code.

## Review and gates

Default review. Lock census: no (atomics only, no lock). It may share one PR with KLIM9 and KLIM3. Size: 200-350 lines.
