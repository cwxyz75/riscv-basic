---
id: ASC2
kind: slice
title: "as-scale 2: resolve first and AsLocks::pair for the calls that name a process; PCtx carries the held spaces (T335 slice B)"
area: kernel
horizon: near
complexity: H
change_risk: H
epic: as-scale
blocked_by: [ASC1]
refs: [T335, OD275, AS1, K5, T214, SCHED-SMP-SPEC, docs/prompts/sync-scale.md]
---

**What.** T335 section 3 (1) and (2), section 5 row B.
- `AsLocks::pair(s, a, b)`: two spaces, the lower process id first, inline, no allocation; equal ids take one. Use it for rows 1-9
  of T335 section 1's caller table: `process_map` and REPLACE's begin, `process_unmap`, `process_protect`, `process_map_info`,
  `process_clone_region` SHARE and PRIVATE, `process_start` and `thread_spawn` (the record is copied in first, holding the
  caller's space alone). SNAPSHOT's walk is excepted; it is ASC3's.
- Each call resolves its handle(s) to the target pid in its `OBJ` section first, then locks the spaces the T335 table says, then
  runs.
- `ksys` stops reaching spaces through `procs.get(pid).aspace.held_mut()`: `PCtx` carries the held spaces and hands them out
  through `AsHold::get_mut(&mut self)` (T214 (1)).
- `AsLocks::all` stays only for the rows not yet moved.

**Spec.** SCHED-SMP-SPEC amendment of 2026-12-04 (a) is in.

**Acceptance, written first.**
- `klock/tests/order.rs` gains a test where a hart holding `AS` 3 and `AS` 7 takes `AS` 9 and is refused. It passes only once ASC5
  sets the class limit to 2, so write it here with `#[ignore]` and a pointer to ASC5, or leave it to ASC5. The engineer chooses
  and records the choice in the PR.
- A `ksys` test per moved call: it holds exactly the spaces the table names (the held set is observable through the test machine
  in `ksys/tests`). This fails today, because the call holds every space.
- The suite's existing `process_*`, `thread_spawn` and `process_start` tests stay green (CI).

**Review.** **Fable** (lock order), in this PR. **PR.** One PR into `epic/as-scale`.
