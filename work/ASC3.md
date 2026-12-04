---
id: ASC3
kind: slice
title: "as-scale 3: unmap, protect and SNAPSHOT walks on the walker with the SNAPSHOT fence and RETRY; the shared-PI paths (T335 slices C and D)"
area: kernel
horizon: near
complexity: H
change_risk: H
epic: as-scale
blocked_by: [ASC2]
refs: [T335, OD275, COW1, TLB2, F5, KW1, OD270, SCHED-SMP-SPEC, docs/prompts/sync-scale.md]
---

**What.** T335 section 3 (3) "the new users" and "Which walks need a fence", section 3 (4), and section 5 rows C and D, in one PR.

Slice C:
- Rows 10, 11 and 13 (`unmap_everywhere`, `protect_everywhere`, `snapshot_protect`) move to ASC1's walker. Each becomes a
  multi-section call: the VMO or range is marked busy for the walk, and a conflicting call meanwhile answers RETRY (KW1).
- The SNAPSHOT fence: `snapshotting` is set on the source under the family lock. A **write** fault on a page of such a VMO takes
  no frame and retries the instruction, on the quiet path and on the full path; reads are not held. The flag is cleared in the
  walk's last section.
- SYSCALLS.md's work-class rows for these calls change in place.

Slice D:
- The shared PI lock path takes the caller's and the owner's spaces as a pair. A changed owner answers `Recheck`; after 8
  rechecks the call answers RETRY, and SYSCALLS.md's `futex_lock_pi` gains RETRY.
- The owner's death takes the dying process's `AS` alone and finds the word through its own writable mapping, or through the VMO
  (a page owned by that VMO), else poisons nothing (F5 allows that).
- `futex_pi_word_present_shared`'s scan of every process is deleted.

**Acceptance, written first.**
- Check 2 of T335 section 4, the SNAPSHOT part: after the call, every mapper of the source and the child agree with the snapshot.
  Its negative control, the fence left out, must fail.
- The suite's `shared_pi_owner_death`, plus a new suite test that locks a shared PI futex while a third process rewrites the word
  and gets RETRY within 8 rechecks.
- `ksys` tests: these calls hold one space at a time, never nested.
- The existing COW and SNAPSHOT suite rows stay green (CI).

**Review.** **Fable** (COW1, TLB2), in this PR. **PR.** One PR into `epic/as-scale`.
