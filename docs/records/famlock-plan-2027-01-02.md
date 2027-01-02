# The boot-image family's lock after dynamic programs: plan (2027-01-02)

A record: a planner's report (Fable, fresh context), adopted for `epic/dynamic` (work item DL10). Nothing in it was booted or
measured by its author, and its take counts are estimates by reading `origin/epic/dynamic` at 57485af9; the measured figures are in
the pull requests of DL10. F0 to F2 are one engineer's; F3 (loader reads) and F4 (the instruction-cache fence) are another's.

**Added when F0 was built (the spec check F1 waited for).** KERNEL-V1-SPEC 4.5 says a fault takes a reference to the region's VMO and asks
the family for the page, and forbids holding the address-space lock across the family lock's slow path; 4.3 gives each family one lock
and does not say a fault must take it. SCHED-SMP-SPEC's amendment (e) asks that no lock with one system-wide instance be taken on a page
fault. A fault served from a table the family published, with no family lock, contradicts none of these, so F1 needs no amendment.

## Verdict

The rise in lock waits is not one bug. Three things are design flaws on per-event paths and one is expected cost; none of them needs to block 8E, but all three should land on `epic/dynamic` before it merges to `main`.

- **Flaw (fault path):** every text fault of every program takes one spin lock, the boot-image family's. That is CONCURRENCY rule 7 in substance, and OD512 and `work/DL4.md` already say "look again when every program comes to this lock".
- **Flaw (exit path):** a family lock can be held across a cross-hart TLB shootdown during unmap and teardown (rule 8).
- **Flaw (needlessly slow mechanism, not a lock):** the loader copies RELRO and data through read requests, about five system calls and two copies per 64 KiB, each touching the same lock several times.
- **Expected cost:** map and unmap bookkeeping under the family lock (Linux has the same at `i_mmap_rwsem`), the second module's regions, symbol binding, and about +72 kB per live process (libos's 15 private pages charged whole, plus loader tables).

Nothing here was booted or measured by me. Take counts per dynamic spawn below are estimates from reading `origin/epic/dynamic` (57485af9); step 0 of the plan replaces them with measured figures. I did not read the spec files.

## What the measured number is

- `debug_stat` 248 counts takes **found held** (`FamCell::lock` in `kernel/src/vmofam.rs`: `try_lock` fails, `spins` += 1), not takes. It varies with host load (6,070 vs 8,002 in two runs), so it is a poor acceptance figure.
- The lock is a plain `klock::Spin`, class `VMO` (lock order row 14), one per family. A family is a VMO plus everything `vmo_create_child` made from it.
- The boot image is one VMO, so one family holds: every boot-image program's text, `lib/libos.so`, every `ProgramImage` child (OD522), every loader-service child (OD523), and memfsd's per-file children. That is every program in the system.
- The lock census's allow-list does not cover class `VMO` (`scripts/lock_census.py`, `COVERED`), because it counts as per-instance. That is how a de facto single-instance lock on a fault path passes review.

## Where the takes come from (dynamic start, by reading)

| Source | Where | Takes of the boot family (estimate) |
|---|---|---|
| Text faults, one per 16-page window | `kcore/src/aspace.rs` `fault_map_page` -> `owe_window` (frozen path) | 1 per window; roughly 20-40 per short program, now over two modules |
| Symbol-table faults during binding | `libos/src/loader.rs` `relocate` reads `.dynsym`/`.gnu.hash`/`.dynstr` of the program and of `libos.so` (702 exported names) | about 5-10, new with 8D |
| Read requests for the header, RELRO and data | `libos/src/map.rs` `read_into`; kernel `ksys/src/aread.rs` (`create_in`, `count_view`, `size_of_vmo`, one section per 16 KiB `STEP_BYTES`, close) | about 4-8 per request, 3-5 requests per program; new with 8D |
| Spawner copies libos's RELRO and data | `svc/src/aload.rs` `copy_segment`, 32 KiB `vmo_read` pieces | a few |
| Mapping each image piece | `process_map` (mapping reference, `maps_insert`) | 1 per region; 4 image regions now, 2 before |
| Unmap at exit | `front_gone` (`maps_remove`) then `Gone::release_one`, each its own section | 2 per region |
| `ProgramImage` child made and released | spawner, then the child's exit | 2-3, new with 8D |
| `bytes_held`, `vmo_record` | loader and spawner | 2-3 |

- A static spawn and exit took 94-98 family takes (OD512). The table suggests a dynamic one takes roughly twice that, which fits contended takes going from about 19 to 30-40 per `busybox true`.
- Relocation itself takes no lock and is already cheap: RELR is applied, GNU hash is used, everything binds at load. It only contributes through the symbol-table faults.

## Two hold-time problems found on the way

1. **Lock held across a shootdown.** `teardown_user_chunk` (`kernel/src/user/lifecycle.rs`) opens a `Session`, clears a chunk, then calls `flush_gone_space` with the session still open; `stack_unmap_step` does the same with `flush_space`. The family of the last region cleared stays locked for the whole SBI remote fence. The TLB2 comment in `unmap_step_in` says this is deliberate (nothing of that family may free a frame a hart still caches). For a frozen family the frames cannot be freed by the unmap, so the hold buys nothing there. Whether the flush is remote depends on the process's `ran_on` set; not measured.
2. **Every executable fault fences every hart.** `page_fault_quiet` (`kernel/src/user/trap.rs`) calls `smp::icache_sync` when `m.exec > 0`: a local `fence.i` plus SBI `remote_fence_i` to **all online harts**, once per faulted window. Its own comment says "Invisible on QEMU". On hardware it empties every hart's instruction cache 20-40 times per program start, and the cost grows with hart count. It is not under the family lock and predates 8D, but it is on the same path and is probably the larger real-hardware cost. Linux fences once per page (`PG_dcache_clean`), not once per mapping.

## Is the lock wait itself the spawn regression?

Probably not much of it. The 200-spawn runs slowed by about 0.5 s while contended takes rose by 2,000-4,000; at tens of microseconds a wait under QEMU that is well under a tenth of the loss. Most of the +12% is extra work: a second module, the read-request round trips, binding, more regions. The lock matters for scaling: with about 200 takes per spawn on one spin lock, system-wide spawn rate is capped at 1/(200 x hold time) whatever the hart count, and every running process's cold text faults queue on the same lock.

## Options considered

| Option | Recommendation | Why |
|---|---|---|
| Lock-free read path for frozen images | **Do now** | Removes the per-fault take; it is what Linux does (RCU page-cache lookup, per-VMA lock, no per-file lock on a fault) |
| End the section before the shootdown for frozen families; one section per region at unmap | **Do now** | Removes the long hold and about one take per region |
| Loader reads a VMO source directly into the mapped piece | **Do now** | One call and one copy per slice in place of five calls and two copies; Files keep read requests (STR20) |
| Skip the icache fence for frozen frames | **Do now**, separate small PR | One fence at seal time covers them; harts coming online already fence |
| RELRO/data by mapping + CoW | **No** | Reverses OD446 (owner); it would also put every process's private pages and write faults into the shared family, which is worse under this lock; RELRO is all written anyway |
| Prelinking | **No** | Incompatible with per-process ASLR, abandoned by Linux distributions; binding is not the cost |
| Map all text at spawn | **No** | 280 libos pages of shared-refcount writes per spawn against about 160 touched; Linux does not do it by default. Revisit the window size once the fault is lock-free |
| Split the boot image into one family per file | **No** | `libos.so` would still be one lock for every program |
| 2 MiB leaf for `libos.so` text; shared page tables | **Later, owner decision** | Real iTLB and fault win on hardware, but needs contiguous aligned image frames, and fixes layout choices (ASLR granularity, executable padding) |
| Shrink libos's 15 private pages | **Later** | +72 kB a process against 76 MB freed breaks even near 1,000 live processes |

## Work plan

All on `epic/dynamic`, in parallel with 8E (kernel files against build and daemon files). Each kernel PR is small, gets a Fable review, and runs the owner's locking exception: one `make os-ktest-4` with `OS_CENSUS_OUT` and `lock_census.py check`.

**F0. Attribution (test and counters only; before 8E, so 8E has a "before").**
- Add a take counter beside `spins` in `FamCell`, and per-path takes for one chosen family under the census feature; read `debug_stat` 110/111 (icache pages and syncs) and the `ran_on` stats around a spawn.
- Commit the temporary suite test PR #1774 left out, reporting per spawn and exit: boot-family takes by path, takes found held, icache syncs, remote fences, instructions (icount).
- Fails first: the test prints the figures and asserts nothing about them yet.

**F1. Frozen fault without the family lock.**
- At seal time build an immutable frame table for a frozen root, published from the family cell and freed through the existing epoch (`klock::epoch`); no new lock.
- At `process_map` (still under the family lock) store in the `Region` the table, the page offset and the inherit limit, for a region of a frozen VMO or of a child that only shows one (`Vmos::frozen`, `shown_root`).
- The fault, holding `AS` as today: read the entries under the epoch, take frame references by the existing compare-and-swap, write the entries. Anything else falls back to the locked path.
- Keep frozen frames out of swap-out, or have swap-out claim the table entry first; the boot image is resident anyway.
- Model test (loom/shuttle) for fault against unmap, child release and region removal; update INVARIANTS row 14 and M3, and LOCK-ALLOW if a row changes.

**F2. Unmap.**
- For a frozen family, end the section before the flush in `teardown_user_chunk` and `stack_unmap_step`.
- Fold `maps_remove` into the post-shootdown release, so a region costs one section.

**F3. Loader reads.**
- In `libos/src/map.rs`, when the image handle is a VMO, map the fill VMO first and `vmo_read` straight into it. Keep `read_into` for a File.
- Later, once F1's table exists, a frozen source can be read without the lock.

**F4. Icache.** No fence on a fault served from a frozen frame; one global fence when the boot image is sealed. Its own item and PR; a per-frame "synced" bit for all other frames is the general form, later.

**Order:** F0 now; 8E proceeds; F1 then F2 (same files), F3 and F4 alongside. Re-run F0's test after 8E and after each fix, and record the figures in each PR.

## Acceptance measurements

Judge on counts that do not depend on host load; report wall time and waits beside them.

- Boot-family takes on a text fault: **0** (F1).
- Boot-family takes per dynamic spawn and exit: at or below the static figure before 8D (94-98); F0 sets the exact target, and I expect well under half of today's.
- No family lock held across a remote fence on exit (F2): a debug assertion in `flush_steps` that the hart's open family is not frozen.
- Remote `fence.i` per spawn for boot-image text: **0** (F4), by `debug_stat` 111.
- Instructions per spawn and exit (icount, as OD512 recorded them): at or below the pre-8D figure; if not, the remainder is named by source.
- Takes found held, 200 `busybox true` and 200 `echo` from 4 threads at 4 harts: at or below 3,903 and 2,209, three runs each.
- 100 `xargs` spawns: at or below 6.6 s, same host conditions, reported as a ratio.
- Unchanged: MemFree after boot, image size, `two_instances_of_a_program_share_their_text`, the lock census.

## Risks

- **F1 is the risky one.** A cached extent in a region is only sound if it can never change: the root is sealed against write and shrink for good, and the child is read-only with no pages. `shown_window` also clips by the file end of a File-made child (`FB_FILED`); if that can move, such regions must stay on the locked path. Needs checking before code.
- F1 changes what INVARIANTS says the fault takes. If KERNEL-V1-SPEC 4.3/4.5 names the family lock on the fault path, it needs an owner amendment first (`kind: decision`); I did not read the spec.
- F2 weakens a TLB2 argument for one case. The case is narrow (frames the VMO's own index still holds), but a wrong judgement is a stale-translation bug; it needs the negative control and a fresh review.
- F4 is invisible on QEMU in correctness terms, so it is "correct by review" like the code it replaces.
- My take counts may be off by a wide margin; if F0 shows the reads or the map/unmap bookkeeping dominate, F3 and F2 move ahead of F1.

## What the owner might disagree with

- **Not blocking 8E.** My reasoning: 8E adds about 22 long-lived processes started once, not a per-event load; the flaw is there today for every ordinary program. An owner who reads "no needlessly slow mechanism" strictly may want F1 first.
- **Calling the family lock a rule-7 violation** when it is formally one per family, and extending the census to treat a frozen shared family as covered.
- **Keeping the boot image out of swap** to make the table immutable.
- **Rejecting CoW for RELRO and data** rather than revisiting OD446, and rejecting prelinking outright.
- **Treating +72 kB per live process as expected** rather than as a regression to fix now.
- **Putting the icache fence in scope** of a lock investigation at all; it is a separate pre-existing cost, but it is the one that real hardware will show first.

### Critical Files for Implementation
All read at `origin/epic/dynamic`; the working tree may differ.
- /Users/c.wellock/riscv-basic/kcore/src/aspace.rs (`fault_map_page`, `owe_window`, `window_lookup`, `shown_root`, `frozen`, `unmap_step_in`, `front_gone`)
- /Users/c.wellock/riscv-basic/kernel/src/vmofam.rs (`FamCell`, `Session::open_cell`/`end`, `seal_for_good`, the `spins` counter)
- /Users/c.wellock/riscv-basic/kernel/src/user/lifecycle.rs (`teardown_user_chunk`, `teardown_release_one`, `stack_unmap_step`)
- /Users/c.wellock/riscv-basic/kernel/src/user/trap.rs (`page_fault_quiet`, `family_stat`; with `kernel/src/smp.rs` `icache_sync`)
- /Users/c.wellock/riscv-basic/libos/src/map.rs (`read_into`, `map_module`, `fill_module`; with `ksys/src/aread.rs` for the kernel half)