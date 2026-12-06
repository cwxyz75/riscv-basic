# The pressure input and the heap's float (T343, OD308)

Written 2026-12-05 by the engineer of T343. A new note; SFU6's text in `done.md`, `decisions.md` and the suite's old comments is append-only history and is not edited.

**What SFU6 found.** `memd_ends_only_a_marked_hog` failed with "CRITICAL expected, got Low" because the kernel heap's `rebalance` credits the surplus of its charged headroom above 2048 frames back to 1024, about a thousand pages, to the free commit in one step. That moves no memory, but the pressure input was `min(free_commit, free_frames)`, so the level left CRITICAL (a band of 235 pages on 256 MiB). SFU6 worked around it in the test with re-climbs.

**What T343 built (OD308).** The commit term is `room + heap_float - HEADROOM_TARGET` (saturating; `Jobs::pressure_commit`), `heap_float` being the heap's ordinary charged headroom as the ledger last heard it. `charge_heap_upto` and `credit_heap` set it before the charge or credit, so one `note_pressure` (one `settle`) carries both; `set_heap_float` refreshes it from the heap's hint on each take of `JOBS` (`heap::at_jobs`) and at a safe point with nothing to move. The cell keeps two words: `room` (the commit room, which `trap.rs`'s swap decision reads) and `commit` (the term the level follows). No new lock, no new atomic read-modify-write, nothing on the slab refill path.

**Known residue, stated.** (1) The float is stale while the heap uses headroom without `JOBS`: the term overstates by at most what was used since the last take, under 2048 frames, real use the frames term already sees. (2) Charging the frames the heap drew from the class-N reserve (`rebalance`'s repay) raises committed without a float change: the memory was already used and the frames term saw it; the step is bounded by the reserve. (3) A default ledger (no heap) has a float equal to the target, so it reads as before.

**Removed from the test.** The re-climb loop before the "memd is at CRITICAL with nothing marked" check and the re-climb while waiting for the kill; kept: the steady-level loop (the machine's own reclaim of pagers' clean pages and stack slots is real memory leaving use).
