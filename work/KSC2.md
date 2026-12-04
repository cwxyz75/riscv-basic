---
id: KSC2
kind: slice
title: "kernel-scans 2: attention per process: kill, stop and suspend reach only the harts running that process's threads"
area: sched
horizon: long
complexity: H
change_risk: H
epic: kernel-scans
blocked_by: [KSC1]
refs: [KSC0, OD275, K6, EX1, J1, J2, docs/prompts/sync-scale.md]
---

**What.** Today `bump_attention()` increments one global epoch (`kernel/src/user/trap.rs`, `user::ATTENTION`) and kill, exit,
stop and suspend each call `smp::kick_others()`, an IPI to every hart (`wake.rs`, `lifecycle.rs`, `calls.rs`). So every process
exit sends O(harts) IPIs and pushes every hart's next return to user mode onto the full path (K6).

Replace this:
- Each process has its own attention word, bumped under the lock *after* the mark (as K6 requires today).
- Each hart publishes the process id of the thread it is running (one word, written at activation).
- The quiet-return check compares the running process's word with the value the hart saw at its last `activate_current`.
- A kill, stop or suspend kicks only the harts whose published process is the target. A hart that activates a thread of the
  target after the mark sees the new word.
- No global epoch remains.

**Acceptance, written first.**
- A host model (pure, `kcore`) of the protocol: mark, bump, publish, check. Under loom: a thread of the target never returns to
  user mode quietly after its process was marked. Negative control: the bump before the mark.
- Suite `killing_one_process_leaves_other_harts_quiet`: at two and four harts, spinner threads of process Q run on the other harts.
  Killing an unrelated process P adds no IPI to Q's harts (the per-hart IPI counters in `debug_stat`) and no full-path return there
  (KSC1's counters plus the quiet-return counter).
- The existing kill, suspend and exception tests stay green.
- INVARIANTS K6 in place.

**Review.** **Fable** (quiet path, K6), in this PR. **PR.** One PR into `epic/kernel-scans`.
