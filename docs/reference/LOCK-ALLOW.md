# The lock allow-list (LA2, OD326 (3), OD328)

**Reference document, changed in place with the code.** It is the allow-list of SCHED-SMP-SPEC's amendment of 2026-12-07 (g): for every class with one
instance or a fixed handful, the paths that may take it outside a refill. `scripts/lock_census.py` parses the two tables below; nothing else in this file
is read. The census it is checked against is `docs/reference/TEST-TOOLS.md`'s "lock census" (LA1, OD327).

## What it is checked against

- **`scripts/lock_census.py check`** runs on every boot that has `census=on`: `scripts/os_boot_test.py` calls it on the `LOCKCENSUS` lines of each boot of its main run
  (`keep_census`; not the `--neg` and expect-panic boots: kernels built with a mechanism off or to fail, whose census means nothing), so every smoke job that boots user code runs it, the epic gate's and `make epic-bisect`'s included, and it can also be run by hand on a
  census artifact (`scripts/lock_census.py check census.txt`). A (class, path) pair of a covered class with `takes > 0` that the Allowed table does not name
  fails the boot, and the failure names the pair, its takes and the path's entries. A census with no `LOCKCENSUS end` line fails too. Takes in the census's
  `refill` column (exception 1: a per-hart cache's refill or drain) are not checked.
- **`scripts/lock_census.py sites`** runs in `make docs-check` (so in the feature gate and in the commit hook): it counts, for each covered class, the call
  sites in `kernel/`, `ksys/`, `klock/` and `kcore/` (tests included) of the entry points in the Sites table, with comments and `fn` definitions left out, and
  **fails unless the count equals the table's**. A higher count is a new take site, which is not allowed (OD326 (3)); a lower one passes only once the PR lowers
  the number here. `scripts/lock_census.py sites --list` prints every site as `class, file:function, entry point`.
- `scripts/lock_census.py merge LOG...` sums the cells of several census files (TSV), and `--self-test` is run by `make docs-check`.

## The rules for changing it

- **A row leaves the list in the PR whose change removes the take; the Sites number goes down with it.** A ticket's acceptance names the rows it removes.
- A row is added only for a take the code **already made** and a run had not yet reached, with the run and the site in the PR (SCHED-SMP-SPEC (g)). A take the
  change itself made goes back to the change.
- `Allowed by` is one of `exception 1` to `exception 4` (SCHED-SMP-SPEC (e): 1 a per-hart cache's refill or drain from a shared pool, 2 a background thread's
  own state, 3 a lock per hardware unit, 4 an administrative call), an OD number, or `to go: <item>` for a take that a planned ticket removes. Every
  row has one; an empty cell fails the check. The `to go` rows are the work: `OBJ0` (`to go: OD326`, until the fix plan names its tickets), `JOBS`
  (`LGS3`), `FRAME` (`MLK1`), `PALLOC` (`MLK2`), `VMOSTORE` (`MLK3`), `HEAP`, `KSTACK` and `ENTROPY` (`MLK4`), `TT` (`TTB1`) and `PI` (`TTB2`); `AIA` and
  `IOMMU` on paths that are not a route change or an I/O domain's own call are `to go: OD326`, as the fix plan names them (LA4's record).
- The rows' class and path are the census's: a class in upper case, a path as the kernel prints it (`DEBUG_WRITE`, `timer_interrupt`, `SYSCALL_n` for a
  call number with no name, `path_200` and `path_201` for the kernel test `census_path_survives_a_switch`, which `census_reap_has_its_own_path` uses too).
- **`exception 1` on `SLOTGROW` and `SLOTLIST`**: the shared slot list is taken only to refill or drain a hart's cache of slots, to grow the table by a chunk
  (which refills), or by a hart that has no cache yet (boot). The census counts the growth's takes and the boot's in `takes`, not in `refill`, because
  `klock::slotpool` raises the refill flag around the cache's own refill and drain alone, so these rows say what they are rather than hide in the unchecked column.
- **`OD328` rows** are the takes of the boot path (one hart, before any user code, not a path a program's steady-state work reaches), of the self-tests' own
  kernel threads (`other_kernel_thread`) and of the kernel test's `path_200` and `path_201`. `OBJ0`, `JOBS` and `PI` are deleted, not narrowed, so even their boot
  takes are `to go`.
- **The classes covered**: `OBJ0`, `COLLECTOR`, `AIA`, `VMOSTORE`, `JOBS`, `PI`, `TT` (instances 0 and 1), `KSTACK`, `IOMMU`, `SLOTGROW`, `FRAME`, `HEAP`,
  `PALLOC`, `ENTROPY`, `UART`, `SLOTLIST`. The per-instance classes (`HT`, `OBJ`, `PORTQ`, `TIMERQ`, `AS`, `FUTEX`, `VMO`, `RQ`) are in the census and not here.
- **Entry points** (the Sites table) are written in backticks. A name is a call (`bkl::section` matches `bkl::section(`, a turbofish allowed); a text with a
  parenthesis in it is taken literally; `@suffix` limits it to the files whose path ends with the suffix (a name that is common elsewhere, a lock static of
  one file). They are the lock statics' own `.lock(` and `.try_lock(`, and every function that returns a guard or runs a closure under the lock. A function
  that is handed on as a value (`get_or_insert_with(jobs)`) is its own entry.
- SLOTGROW, SLOTLIST (exception 1) and COLLECTOR (exception 2) also have rows for every creating call that the code already lets reach them, whether or not the checkpoint run did (`is_creating` in `trap.rs` for the collector's help; every call that allocates a slot for the others).
- **`switch_reap`** (a path of its own, `census::path::SWITCH_REAP`): the work a context switch does after it, on whichever thread resumed: `thread::switch_done` (the thread table's second instance, `home_of`) and `thread::reap_prev`, which frees the detached thread the hart replaced (`reap_if_dead`, `drop_reaped`, the drop of its `KThread`). Run 47968164690 of the epic PR #910 charged the reap to the path of the resumed thread (`KSTACK` on `PROCESS_CREATE`, `PROCESS_UNMAP` and `PROCESS_EXIT` in three jobs), so a take of the switch looked like a take of a system call. Its takes, by reading the code: `TT` (`kernel()` and the scheduler's table) and `KSTACK` (`Drop for KStack`: the slot lock). The blocks it frees are small (a thread's table node and context are under the heap's 2048-byte slab limit, `slab::MAX_SMALL`: `KERNEL_THREAD_BYTES` is 1024 for both), so they go to the hart's magazine and `HEAP` and `PALLOC` are taken only in a drain, which is the refill column. Both rows go with the ticket that deletes the class's lock (`TTB1`, `MLK4`).
- **`call_tail_drain`** (a path of its own, `census::path::CALL_TAIL_DRAIN`): the deferred work at the tail of a call or fault, which is other calls' work run on whichever call is current: `iommu::drain` (`kernel/src/arch/riscv64/iommu.rs`: the destructions a close began, the moves of a hart's evacuation, the charges of freed vectors; also run at the end of a teardown), and in `calls::cow_sync` `drain_dying` (the pages of VMOs that other calls closed, `vmofam::drain_step`) and `send_notices` (the pagers' dirty hints). `copy_sync` is the thread's own copies and stays on the call's path. Run 47968164690 (the epic PR #910) found these takes on call paths (`IOMMU` and `AIA` on `VMO_READ`, `VMOSTORE` on `JOB_CREATE`; the `VMOSTORE` takes on `IODOMAIN_GRANT_VECTOR` are the call's own, below). Rows by class, with the site: `OBJ0` (`Kenv::obj`, `obj_iommu`, `irq`, `irq_iommu` in `iommu.rs`: `user::with_caller` and `with_caller_opt`), `AIA` (`Kenv::irq`, `irq_iommu`: `aia::with_irq`), `IOMMU` (`Kenv::locked`, `LazyIommu`, the `STATE.lock()` that ends `drain`), `JOBS` (`Kenv::irq`, `irq_iommu`: `kmem::lazy_jobs`), `VMOSTORE` (`Kenv::obj`, `mem`: `vmofam::Session::call`; `vmofam::drain_step`'s `STORE.lock()`), `FRAME` (`Kenv::frame`, `iommu`: `kmem::frames`; the sessions' tails), `HEAP` (`heap::at_jobs` under every `kmem::jobs` and `heap::at_section_end` at a session's end: since LGS2, OD341, neither takes `HEAP`, `debug_stat` 354; the rows stay for `MLK4`, which removes them on its census), `PALLOC` (the frames those and the drain give back: `kmem::set_heap_drawn`, `frame_free_sole`), and `TT` (`thread::pick_next`: a switch inside the drain, at the end of the outermost `bkl::section` of `with_caller_opt` or at `Kenv::relax`'s `irq::window`). `HEAP`, `PALLOC` and `TT` were seen by a local one-hart kernel-only boot of this change (150, 625 and 46 takes on 237 entries) before the rows were written; the rest are from reading the code, as the epic's first list was not (so they are the first to prune in LA7). They go with OD326 (the drain under `OBJ0`) or the class's item. The take pre-dates the epic (IOMMU6, IOMMU7).
- **`VMOSTORE` on `IODOMAIN_GRANT_VECTOR`** is on the call's own path, not `call_tail_drain`'s: the call ends in `settle_vectors`, which runs `drain_destructions`, `finish_destroy` and `e.mem` (`vmofam::Session::call`, which can take `STORE`) inside the call (`ksys/src/iodomain.rs`; `move_vector_here`'s `settle_moves` likewise). That is other calls' deferred work done in this call, outside the drain's tag: LA7 should weigh giving it the drain's path. The epic gate's run 47975120325 (smoke a, PR #910 at 17496747) found it, 6 takes in 177 entries, with `call_tail_drain` already in place. It pre-dates the epic (IOMMU6).
- **`PI` on `PROCESS_MAP`**: the same run's `ktest release` job found 2 takes in 29722 entries. **The site is not pinned.** `PI` already has rows on many calls that do not donate (`EVENT_CREATE`, `HANDLE_CLOSE`, `PORT_CREATE`), so this is likely shared work run inside the current call rather than the call's own. The candidates from the code are a pager wait during the call's user copy (`user::fence::wait`, a donating wait) and a thread's removal from the donation graph in a section's end-of-section cleanup (`thread::pi_op_changes` with `remove_thread`). LA7 attributes it from the census. The take pre-dates the epic.
- **The device-domain calls' memory session** (epic gate run 47978350237 on PR #910: `VMOSTORE` on `IODOMAIN_CREATE`, 6 takes in 128 entries; `HEAP` on `IODOMAIN_UNMAP`, 1 in 21). In `kernel/src/arch/riscv64/iommu.rs`, `Kenv::obj` and `Kenv::mem` open a memory session (`vmofam::Session::call`, which can take `STORE`; `HEAP` at the session's end), and `Kenv::irq` and `irq_iommu` take the lazy ledger (`kmem::lazy_jobs`; `HEAP` through `heap::at_jobs`, which takes none since LGS2: the rows stay for `MLK4`'s census). Rows for the calls whose code (`ksys/src/iodomain.rs`) uses those: `VMOSTORE` on `IODOMAIN_CREATE` (`e.obj`, `e.mem`); `HEAP` on `IODOMAIN_MAP` (`e.obj`, `e.mem`), `IODOMAIN_UNMAP` (`e.obj`; `e.mem` through `unmap_in`, `settle_pending`, `release`) and `IODOMAIN_GRANT_VECTOR` (`e.irq_iommu`, `e.irq`). Calls that use only `obj_iommu` (`iodomain_fault_read`) or only `e.irq` with no charge are not given rows on this reading. The takes pre-date the epic (IOMMU6, IOMMU7).
- **`PI` on `VMO_CREATE`** (the same run, `ktest`: 2 takes in 18801 entries): as `PI` on `PROCESS_MAP` above, the site is not pinned; `vmo_create` makes no donation of its own.
- **`JOBS` and `HEAP` on `device_interrupt` and `timer_interrupt`**: the trap's tail runs `heap::service` (`trap.rs`: `external_trap`, `ipi_trap`, the timer's kernel-code branch), which calls `heap::rebalance_headroom` (`kernel/src/heap.rs`) when the headroom wants it: one take of `JOBS` (`kmem::jobs`) and two of `HEAP` (`at_jobs` inside it and `with_heaps`). Run 47968164690 saw it on `device_interrupt` (`JOBS` 1, `HEAP` 2); `timer_interrupt` is the same call. Since LGS2 (OD341) the rebalance takes neither (the account and the commit are the machine's atomics; only `PALLOC`, for the leaf's floor). They go with `LGS3` and `MLK4`, on their census.
- The first list was made from the checkpoint smoke of `epic/lock-audit` (run 47959426214: eleven kernel jobs, twelve boots of the suite and the kernel-only
  tests at one, two and four harts) after LA1; its census artifacts, summed with `merge`, gave the pairs below.

## Allowed takes

| Class | Path | Allowed by |
|---|---|---|
| OBJ0 | `CHANNEL_CALL` | to go: OD326 |
| OBJ0 | `CHANNEL_CREATE` | to go: OD326 |
| OBJ0 | `CHANNEL_READ` | to go: OD326 |
| OBJ0 | `CHANNEL_READ_TXID` | to go: OD326 |
| OBJ0 | `CHANNEL_WRITE` | to go: OD326 |
| OBJ0 | `DEBUG_STAT` | to go: OD326 |
| OBJ0 | `DEBUG_WRITE` | to go: OD326 |
| OBJ0 | `EVENT_CREATE` | to go: OD326 |
| OBJ0 | `EVENT_SIGNAL` | to go: OD326 |
| OBJ0 | `EXCEPTION_RESUME` | to go: OD326 |
| OBJ0 | `FUTEX_LOCK_PI` | to go: OD326 |
| OBJ0 | `FUTEX_REQUEUE` | to go: OD326 |
| OBJ0 | `FUTEX_UNLOCK_PI` | to go: OD326 |
| OBJ0 | `FUTEX_WAIT` | to go: OD326 |
| OBJ0 | `FUTEX_WAKE` | to go: OD326 |
| OBJ0 | `HANDLE_CLOSE` | to go: OD326 |
| OBJ0 | `HANDLE_DUPLICATE` | to go: OD326 |
| OBJ0 | `HANDLE_REPLACE` | to go: OD326 |
| OBJ0 | `HART_INFO` | to go: OD326 |
| OBJ0 | `HART_SET_ONLINE` | to go: OD326 |
| OBJ0 | `INTERRUPT_ACK` | to go: OD326 |
| OBJ0 | `INTERRUPT_CREATE` | to go: OD326 |
| OBJ0 | `INTERRUPT_DELIVER_HERE` | to go: OD326 |
| OBJ0 | `IODOMAIN_CREATE` | to go: OD326 |
| OBJ0 | `IODOMAIN_DESTROY` | to go: OD326 |
| OBJ0 | `IODOMAIN_FAULT_READ` | to go: OD326 |
| OBJ0 | `IODOMAIN_GRANT_VECTOR` | to go: OD326 |
| OBJ0 | `IODOMAIN_MAP` | to go: OD326 |
| OBJ0 | `IODOMAIN_UNMAP` | to go: OD326 |
| OBJ0 | `JOB_CREATE` | to go: OD326 |
| OBJ0 | `JOB_EXCEPTION_CHANNEL` | to go: OD326 |
| OBJ0 | `JOB_KILL` | to go: OD326 |
| OBJ0 | `JOB_SET_LIMITS` | to go: OD326 |
| OBJ0 | `JOB_SET_NONPAGED` | to go: OD326 |
| OBJ0 | `JOB_SET_SCHED` | to go: OD326 |
| OBJ0 | `MEMORY_PRESSURE_CREATE` | to go: OD326 |
| OBJ0 | `OBJECT_GET_INFO` | to go: OD326 |
| OBJ0 | `OBJECT_SET_NAME` | to go: OD326 |
| OBJ0 | `OBJECT_SIGNALS` | to go: OD326 |
| OBJ0 | `OBJECT_WAIT` | to go: OD326 |
| OBJ0 | `PAGER_CREATE` | to go: OD326 |
| OBJ0 | `PAGER_CREATE_VMO` | to go: OD326 |
| OBJ0 | `PAGER_FAIL` | to go: OD326 |
| OBJ0 | `PAGER_QUERY_DIRTY` | to go: OD326 |
| OBJ0 | `PAGER_SUPPLY` | to go: OD326 |
| OBJ0 | `PAGER_WRITEBACK_BEGIN` | to go: OD326 |
| OBJ0 | `PAGER_WRITEBACK_DONE` | to go: OD326 |
| OBJ0 | `PORT_BIND` | to go: OD326 |
| OBJ0 | `PORT_CREATE` | to go: OD326 |
| OBJ0 | `PORT_QUEUE` | to go: OD326 |
| OBJ0 | `PORT_REARM` | to go: OD326 |
| OBJ0 | `PORT_UNBIND` | to go: OD326 |
| OBJ0 | `PORT_WAIT_MANY` | to go: OD326 |
| OBJ0 | `PROCESS_CLONE_HANDLES` | to go: OD326 |
| OBJ0 | `PROCESS_CLONE_REGION` | to go: OD326 |
| OBJ0 | `PROCESS_CREATE` | to go: OD326 |
| OBJ0 | `PROCESS_EXCEPTION_CHANNEL` | to go: OD326 |
| OBJ0 | `PROCESS_EXIT` | to go: OD326 |
| OBJ0 | `PROCESS_KILL` | to go: OD326 |
| OBJ0 | `PROCESS_MAP` | to go: OD326 |
| OBJ0 | `PROCESS_MAP_INFO` | to go: OD326 |
| OBJ0 | `PROCESS_PROTECT` | to go: OD326 |
| OBJ0 | `PROCESS_RESUME` | to go: OD326 |
| OBJ0 | `PROCESS_SELF` | to go: OD326 |
| OBJ0 | `PROCESS_START` | to go: OD326 |
| OBJ0 | `PROCESS_SUSPEND` | to go: OD326 |
| OBJ0 | `PROCESS_SYNC_ICACHE` | to go: OD326 |
| OBJ0 | `PROCESS_UNMAP` | to go: OD326 |
| OBJ0 | `RESOURCE_DTB` | to go: OD326 |
| OBJ0 | `RESOURCE_SWAP` | to go: OD326 |
| OBJ0 | `SOCKET_CREATE` | to go: OD326 |
| OBJ0 | `SOCKET_READ` | to go: OD326 |
| OBJ0 | `SOCKET_SHUTDOWN` | to go: OD326 |
| OBJ0 | `SOCKET_WRITE` | to go: OD326 |
| OBJ0 | `SWAP_ATTACH` | to go: OD326 |
| OBJ0 | `SWAP_DONE` | to go: OD326 |
| OBJ0 | `SYSCALL_101` | to go: OD326 |
| OBJ0 | `SYSCALL_103` | to go: OD326 |
| OBJ0 | `SYSCALL_105` | to go: OD326 |
| OBJ0 | `SYSCALL_11` | to go: OD326 |
| OBJ0 | `SYSCALL_111` | to go: OD326 |
| OBJ0 | `SYSCALL_113` | to go: OD326 |
| OBJ0 | `SYSCALL_115` | to go: OD326 |
| OBJ0 | `SYSCALL_121` | to go: OD326 |
| OBJ0 | `SYSCALL_123` | to go: OD326 |
| OBJ0 | `SYSCALL_124` | to go: OD326 |
| OBJ0 | `SYSCALL_125` | to go: OD326 |
| OBJ0 | `SYSCALL_126` | to go: OD326 |
| OBJ0 | `SYSCALL_13` | to go: OD326 |
| OBJ0 | `SYSCALL_14` | to go: OD326 |
| OBJ0 | `SYSCALL_15` | to go: OD326 |
| OBJ0 | `SYSCALL_16` | to go: OD326 |
| OBJ0 | `SYSCALL_17` | to go: OD326 |
| OBJ0 | `SYSCALL_18` | to go: OD326 |
| OBJ0 | `SYSCALL_19` | to go: OD326 |
| OBJ0 | `SYSCALL_2` | to go: OD326 |
| OBJ0 | `SYSCALL_25` | to go: OD326 |
| OBJ0 | `SYSCALL_26` | to go: OD326 |
| OBJ0 | `SYSCALL_27` | to go: OD326 |
| OBJ0 | `SYSCALL_28` | to go: OD326 |
| OBJ0 | `SYSCALL_29` | to go: OD326 |
| OBJ0 | `SYSCALL_3` | to go: OD326 |
| OBJ0 | `SYSCALL_38` | to go: OD326 |
| OBJ0 | `SYSCALL_40` | to go: OD326 |
| OBJ0 | `SYSCALL_43` | to go: OD326 |
| OBJ0 | `SYSCALL_45` | to go: OD326 |
| OBJ0 | `SYSCALL_46` | to go: OD326 |
| OBJ0 | `SYSCALL_48` | to go: OD326 |
| OBJ0 | `SYSCALL_5` | to go: OD326 |
| OBJ0 | `SYSCALL_50` | to go: OD326 |
| OBJ0 | `SYSCALL_56` | to go: OD326 |
| OBJ0 | `SYSCALL_58` | to go: OD326 |
| OBJ0 | `SYSCALL_6` | to go: OD326 |
| OBJ0 | `SYSCALL_60` | to go: OD326 |
| OBJ0 | `SYSCALL_62` | to go: OD326 |
| OBJ0 | `SYSCALL_63` | to go: OD326 |
| OBJ0 | `SYSCALL_66` | to go: OD326 |
| OBJ0 | `SYSCALL_7` | to go: OD326 |
| OBJ0 | `SYSCALL_78` | to go: OD326 |
| OBJ0 | `SYSCALL_8` | to go: OD326 |
| OBJ0 | `SYSCALL_88` | to go: OD326 |
| OBJ0 | `SYSCALL_9` | to go: OD326 |
| OBJ0 | `SYSCALL_92` | to go: OD326 |
| OBJ0 | `SYSCALL_94` | to go: OD326 |
| OBJ0 | `SYSCALL_95` | to go: OD326 |
| OBJ0 | `SYSCALL_98` | to go: OD326 |
| OBJ0 | `SYSCALL_99` | to go: OD326 |
| OBJ0 | `SYSTEM_SET_PLACEMENT` | to go: OD326 |
| OBJ0 | `SYSTEM_SUSPEND` | to go: OD326 |
| OBJ0 | `THREAD_EXIT` | to go: OD326 |
| OBJ0 | `THREAD_INTERRUPT` | to go: OD326 |
| OBJ0 | `THREAD_READ_STATE` | to go: OD326 |
| OBJ0 | `THREAD_RESUME` | to go: OD326 |
| OBJ0 | `THREAD_SET_SCHED` | to go: OD326 |
| OBJ0 | `THREAD_SPAWN` | to go: OD326 |
| OBJ0 | `THREAD_SUSPEND` | to go: OD326 |
| OBJ0 | `THREAD_WRITE_STATE` | to go: OD326 |
| OBJ0 | `THREAD_YIELD` | to go: OD326 |
| OBJ0 | `TIMER_CANCEL` | to go: OD326 |
| OBJ0 | `TIMER_CREATE` | to go: OD326 |
| OBJ0 | `TIMER_SET` | to go: OD326 |
| OBJ0 | `TIMER_TAKE` | to go: OD326 |
| OBJ0 | `VMO_COMMIT` | to go: OD326 |
| OBJ0 | `VMO_CREATE` | to go: OD326 |
| OBJ0 | `VMO_CREATE_CHILD` | to go: OD326 |
| OBJ0 | `VMO_CREATE_DMA_IN` | to go: OD326 |
| OBJ0 | `VMO_CREATE_PHYSICAL` | to go: OD326 |
| OBJ0 | `VMO_DECOMMIT` | to go: OD326 |
| OBJ0 | `VMO_READ` | to go: OD326 |
| OBJ0 | `VMO_SET_SIZE` | to go: OD326 |
| OBJ0 | `VMO_WRITE` | to go: OD326 |
| OBJ0 | `boot` | to go: OD326 |
| OBJ0 | `call_tail_drain` | to go: OD326 |
| OBJ0 | `collector` | to go: OD326 |
| OBJ0 | `device_interrupt` | to go: OD326 |
| OBJ0 | `fp_trap` | to go: OD326 |
| OBJ0 | `idle` | to go: OD326 |
| OBJ0 | `other_exception` | to go: OD326 |
| OBJ0 | `other_kernel_thread` | to go: OD326 |
| OBJ0 | `page_fault_full` | to go: OD326 |
| OBJ0 | `page_fault_quiet` | to go: OD326 |
| OBJ0 | `return_tail` | to go: OD326 |
| OBJ0 | `timer_interrupt` | to go: OD326 |
| COLLECTOR | `CHANNEL_CREATE` | exception 2 |
| COLLECTOR | `EVENT_CREATE` | exception 2 |
| COLLECTOR | `INTERRUPT_CREATE` | exception 2 |
| COLLECTOR | `PORT_CREATE` | exception 2 |
| COLLECTOR | `SOCKET_CREATE` | exception 2 |
| COLLECTOR | `TIMER_CREATE` | exception 2 |
| COLLECTOR | `collector` | exception 2 |
| AIA | `CHANNEL_READ` | to go: OD326 |
| AIA | `DEBUG_STAT` | exception 4 |
| AIA | `HANDLE_CLOSE` | to go: OD326 |
| AIA | `HANDLE_DUPLICATE` | to go: OD326 |
| AIA | `HART_SET_ONLINE` | exception 4 |
| AIA | `INTERRUPT_ACK` | to go: OD326 |
| AIA | `INTERRUPT_CREATE` | exception 4 |
| AIA | `INTERRUPT_DELIVER_HERE` | exception 4 |
| AIA | `IODOMAIN_DESTROY` | exception 4 |
| AIA | `IODOMAIN_GRANT_VECTOR` | exception 4 |
| AIA | `JOB_KILL` | to go: OD326 |
| AIA | `OBJECT_GET_INFO` | to go: OD326 |
| AIA | `OBJECT_SIGNALS` | to go: OD326 |
| AIA | `OBJECT_WAIT` | to go: OD326 |
| AIA | `PORT_CREATE` | to go: OD326 |
| AIA | `PORT_UNBIND` | to go: OD326 |
| AIA | `PORT_WAIT_MANY` | to go: OD326 |
| AIA | `PROCESS_EXIT` | to go: OD326 |
| AIA | `PROCESS_KILL` | to go: OD326 |
| AIA | `PROCESS_MAP` | to go: OD326 |
| AIA | `PROCESS_SELF` | to go: OD326 |
| AIA | `boot` | OD328 |
| AIA | `call_tail_drain` | to go: OD326 |
| AIA | `collector` | to go: OD326 |
| AIA | `device_interrupt` | to go: OD326 |
| AIA | `page_fault_full` | to go: OD326 |
| AIA | `return_tail` | to go: OD326 |
| VMOSTORE | `CHANNEL_CREATE` | to go: MLK3 |
| VMOSTORE | `CHANNEL_READ` | to go: MLK3 |
| VMOSTORE | `CHANNEL_WRITE` | to go: MLK3 |
| VMOSTORE | `DEBUG_STAT` | to go: MLK3 |
| VMOSTORE | `DEBUG_WRITE` | to go: MLK3 |
| VMOSTORE | `EVENT_CREATE` | to go: MLK3 |
| VMOSTORE | `FUTEX_WAIT` | to go: MLK3 |
| VMOSTORE | `HANDLE_CLOSE` | to go: MLK3 |
| VMOSTORE | `HANDLE_DUPLICATE` | to go: MLK3 |
| VMOSTORE | `IODOMAIN_DESTROY` | to go: MLK3 |
| VMOSTORE | `IODOMAIN_MAP` | to go: MLK3 |
| VMOSTORE | `IODOMAIN_UNMAP` | to go: MLK3 |
| VMOSTORE | `JOB_KILL` | to go: MLK3 |
| VMOSTORE | `OBJECT_GET_INFO` | to go: MLK3 |
| VMOSTORE | `OBJECT_SET_NAME` | to go: MLK3 |
| VMOSTORE | `OBJECT_SIGNALS` | to go: MLK3 |
| VMOSTORE | `OBJECT_WAIT` | to go: MLK3 |
| VMOSTORE | `PAGER_CREATE_VMO` | to go: MLK3 |
| VMOSTORE | `PAGER_FAIL` | to go: MLK3 |
| VMOSTORE | `PAGER_QUERY_DIRTY` | to go: MLK3 |
| VMOSTORE | `PAGER_SUPPLY` | to go: MLK3 |
| VMOSTORE | `PAGER_WRITEBACK_BEGIN` | to go: MLK3 |
| VMOSTORE | `PAGER_WRITEBACK_DONE` | to go: MLK3 |
| VMOSTORE | `PORT_BIND` | to go: MLK3 |
| VMOSTORE | `PORT_CREATE` | to go: MLK3 |
| VMOSTORE | `PORT_UNBIND` | to go: MLK3 |
| VMOSTORE | `PORT_WAIT_MANY` | to go: MLK3 |
| VMOSTORE | `PROCESS_CLONE_REGION` | to go: MLK3 |
| VMOSTORE | `PROCESS_CREATE` | to go: MLK3 |
| VMOSTORE | `PROCESS_EXIT` | to go: MLK3 |
| VMOSTORE | `PROCESS_KILL` | to go: MLK3 |
| VMOSTORE | `PROCESS_MAP` | to go: MLK3 |
| VMOSTORE | `PROCESS_MAP_INFO` | to go: MLK3 |
| VMOSTORE | `PROCESS_PROTECT` | to go: MLK3 |
| VMOSTORE | `PROCESS_SELF` | to go: MLK3 |
| VMOSTORE | `PROCESS_START` | to go: MLK3 |
| VMOSTORE | `PROCESS_UNMAP` | to go: MLK3 |
| VMOSTORE | `RESOURCE_DTB` | to go: MLK3 |
| VMOSTORE | `SOCKET_CREATE` | to go: MLK3 |
| VMOSTORE | `SOCKET_READ` | to go: MLK3 |
| VMOSTORE | `SOCKET_WRITE` | to go: MLK3 |
| VMOSTORE | `SWAP_ATTACH` | to go: MLK3 |
| VMOSTORE | `SWAP_DONE` | to go: MLK3 |
| VMOSTORE | `THREAD_EXIT` | to go: MLK3 |
| VMOSTORE | `THREAD_SPAWN` | to go: MLK3 |
| VMOSTORE | `THREAD_YIELD` | to go: MLK3 |
| VMOSTORE | `VMO_COMMIT` | to go: MLK3 |
| VMOSTORE | `VMO_CREATE` | to go: MLK3 |
| VMOSTORE | `VMO_CREATE_CHILD` | to go: MLK3 |
| VMOSTORE | `VMO_CREATE_DMA_IN` | to go: MLK3 |
| VMOSTORE | `VMO_CREATE_PHYSICAL` | to go: MLK3 |
| VMOSTORE | `VMO_DECOMMIT` | to go: MLK3 |
| VMOSTORE | `VMO_READ` | to go: MLK3 |
| VMOSTORE | `VMO_SET_SIZE` | to go: MLK3 |
| VMOSTORE | `VMO_WRITE` | to go: MLK3 |
| VMOSTORE | `boot` | OD328 |
| VMOSTORE | `call_tail_drain` | to go: MLK3 |
| VMOSTORE | `collector` | to go: MLK3 |
| VMOSTORE | `fp_trap` | to go: MLK3 |
| VMOSTORE | `idle` | to go: MLK3 |
| VMOSTORE | `other_kernel_thread` | OD328 |
| VMOSTORE | `page_fault_full` | to go: MLK3 |
| VMOSTORE | `page_fault_quiet` | to go: MLK3 |
| VMOSTORE | `return_tail` | to go: MLK3 |
| VMOSTORE | `IODOMAIN_GRANT_VECTOR` | to go: MLK3 |
| VMOSTORE | `IODOMAIN_CREATE` | to go: MLK3 |
| JOBS | `CHANNEL_CALL` | to go: LGS3 |
| JOBS | `CHANNEL_CREATE` | to go: LGS3 |
| JOBS | `CHANNEL_READ` | to go: LGS3 |
| JOBS | `CHANNEL_READ_TXID` | to go: LGS3 |
| JOBS | `CHANNEL_WRITE` | to go: LGS3 |
| JOBS | `DEBUG_STAT` | to go: LGS3 |
| JOBS | `DEBUG_WRITE` | to go: LGS3 |
| JOBS | `EVENT_CREATE` | to go: LGS3 |
| JOBS | `EXCEPTION_RESUME` | to go: LGS3 |
| JOBS | `FUTEX_LOCK_PI` | to go: LGS3 |
| JOBS | `FUTEX_REQUEUE` | to go: LGS3 |
| JOBS | `FUTEX_UNLOCK_PI` | to go: LGS3 |
| JOBS | `FUTEX_WAIT` | to go: LGS3 |
| JOBS | `FUTEX_WAKE` | to go: LGS3 |
| JOBS | `HANDLE_CLOSE` | to go: LGS3 |
| JOBS | `HANDLE_DUPLICATE` | to go: LGS3 |
| JOBS | `HANDLE_REPLACE` | to go: LGS3 |
| JOBS | `INTERRUPT_CREATE` | to go: LGS3 |
| JOBS | `IODOMAIN_CREATE` | to go: LGS3 |
| JOBS | `IODOMAIN_DESTROY` | to go: LGS3 |
| JOBS | `IODOMAIN_GRANT_VECTOR` | to go: LGS3 |
| JOBS | `IODOMAIN_MAP` | to go: LGS3 |
| JOBS | `IODOMAIN_UNMAP` | to go: LGS3 |
| JOBS | `JOB_CREATE` | to go: LGS3 |
| JOBS | `JOB_EXCEPTION_CHANNEL` | to go: LGS3 |
| JOBS | `JOB_KILL` | to go: LGS3 |
| JOBS | `JOB_SET_LIMITS` | to go: LGS3 |
| JOBS | `JOB_SET_NONPAGED` | to go: LGS3 |
| JOBS | `JOB_SET_SCHED` | to go: LGS3 |
| JOBS | `MEMORY_PRESSURE_CREATE` | to go: LGS3 |
| JOBS | `OBJECT_GET_INFO` | to go: LGS3 |
| JOBS | `OBJECT_SET_NAME` | to go: LGS3 |
| JOBS | `OBJECT_SIGNALS` | to go: LGS3 |
| JOBS | `OBJECT_WAIT` | to go: LGS3 |
| JOBS | `PAGER_CREATE` | to go: LGS3 |
| JOBS | `PAGER_CREATE_VMO` | to go: LGS3 |
| JOBS | `PAGER_QUERY_DIRTY` | to go: LGS3 |
| JOBS | `PAGER_SUPPLY` | to go: LGS3 |
| JOBS | `PAGER_WRITEBACK_BEGIN` | to go: LGS3 |
| JOBS | `PORT_BIND` | to go: LGS3 |
| JOBS | `PORT_CREATE` | to go: LGS3 |
| JOBS | `PORT_QUEUE` | to go: LGS3 |
| JOBS | `PORT_REARM` | to go: LGS3 |
| JOBS | `PORT_UNBIND` | to go: LGS3 |
| JOBS | `PORT_WAIT_MANY` | to go: LGS3 |
| JOBS | `PROCESS_CLONE_HANDLES` | to go: LGS3 |
| JOBS | `PROCESS_CLONE_REGION` | to go: LGS3 |
| JOBS | `PROCESS_CREATE` | to go: LGS3 |
| JOBS | `PROCESS_EXCEPTION_CHANNEL` | to go: LGS3 |
| JOBS | `PROCESS_EXIT` | to go: LGS3 |
| JOBS | `PROCESS_KILL` | to go: LGS3 |
| JOBS | `PROCESS_MAP` | to go: LGS3 |
| JOBS | `PROCESS_MAP_INFO` | to go: LGS3 |
| JOBS | `PROCESS_PROTECT` | to go: LGS3 |
| JOBS | `PROCESS_SELF` | to go: LGS3 |
| JOBS | `PROCESS_START` | to go: LGS3 |
| JOBS | `PROCESS_UNMAP` | to go: LGS3 |
| JOBS | `RESOURCE_DTB` | to go: LGS3 |
| JOBS | `RESOURCE_SWAP` | to go: LGS3 |
| JOBS | `SOCKET_CREATE` | to go: LGS3 |
| JOBS | `SOCKET_READ` | to go: LGS3 |
| JOBS | `SOCKET_WRITE` | to go: LGS3 |
| JOBS | `SWAP_ATTACH` | to go: LGS3 |
| JOBS | `SWAP_DONE` | to go: LGS3 |
| JOBS | `THREAD_EXIT` | to go: LGS3 |
| JOBS | `THREAD_READ_STATE` | to go: LGS3 |
| JOBS | `THREAD_SET_SCHED` | to go: LGS3 |
| JOBS | `THREAD_SPAWN` | to go: LGS3 |
| JOBS | `THREAD_WRITE_STATE` | to go: LGS3 |
| JOBS | `THREAD_YIELD` | to go: LGS3 |
| JOBS | `TIMER_CREATE` | to go: LGS3 |
| JOBS | `TIMER_SET` | to go: LGS3 |
| JOBS | `VMO_COMMIT` | to go: LGS3 |
| JOBS | `VMO_CREATE` | to go: LGS3 |
| JOBS | `VMO_CREATE_CHILD` | to go: LGS3 |
| JOBS | `VMO_CREATE_DMA_IN` | to go: LGS3 |
| JOBS | `VMO_CREATE_PHYSICAL` | to go: LGS3 |
| JOBS | `VMO_DECOMMIT` | to go: LGS3 |
| JOBS | `VMO_READ` | to go: LGS3 |
| JOBS | `VMO_SET_SIZE` | to go: LGS3 |
| JOBS | `VMO_WRITE` | to go: LGS3 |
| JOBS | `boot` | to go: LGS3 |
| JOBS | `call_tail_drain` | to go: LGS3 |
| JOBS | `collector` | to go: LGS3 |
| JOBS | `device_interrupt` | to go: LGS3 |
| JOBS | `fp_trap` | to go: LGS3 |
| JOBS | `idle` | to go: LGS3 |
| JOBS | `other_kernel_thread` | to go: LGS3 |
| JOBS | `page_fault_full` | to go: LGS3 |
| JOBS | `page_fault_quiet` | to go: LGS3 |
| JOBS | `return_tail` | to go: LGS3 |
| JOBS | `timer_interrupt` | to go: LGS3 |
| PI | `CHANNEL_CALL` | to go: TTB2 |
| PI | `CHANNEL_READ` | to go: TTB2 |
| PI | `CHANNEL_WRITE` | to go: TTB2 |
| PI | `EVENT_CREATE` | to go: TTB2 |
| PI | `FUTEX_LOCK_PI` | to go: TTB2 |
| PI | `FUTEX_UNLOCK_PI` | to go: TTB2 |
| PI | `FUTEX_WAIT` | to go: TTB2 |
| PI | `FUTEX_WAKE` | to go: TTB2 |
| PI | `HANDLE_CLOSE` | to go: TTB2 |
| PI | `HANDLE_DUPLICATE` | to go: TTB2 |
| PI | `IODOMAIN_DESTROY` | to go: TTB2 |
| PI | `JOB_SET_SCHED` | to go: TTB2 |
| PI | `OBJECT_GET_INFO` | to go: TTB2 |
| PI | `OBJECT_SIGNALS` | to go: TTB2 |
| PI | `OBJECT_WAIT` | to go: TTB2 |
| PI | `PORT_CREATE` | to go: TTB2 |
| PI | `PORT_UNBIND` | to go: TTB2 |
| PI | `PORT_WAIT_MANY` | to go: TTB2 |
| PI | `PROCESS_EXIT` | to go: TTB2 |
| PI | `PROCESS_SELF` | to go: TTB2 |
| PI | `PROCESS_START` | to go: TTB2 |
| PI | `SOCKET_WRITE` | to go: TTB2 |
| PI | `SWAP_DONE` | to go: TTB2 |
| PI | `THREAD_EXIT` | to go: TTB2 |
| PI | `THREAD_SET_SCHED` | to go: TTB2 |
| PI | `THREAD_SPAWN` | to go: TTB2 |
| PI | `THREAD_YIELD` | to go: TTB2 |
| PI | `VMO_CREATE_CHILD` | to go: TTB2 |
| PI | `VMO_DECOMMIT` | to go: TTB2 |
| PI | `VMO_READ` | to go: TTB2 |
| PI | `VMO_WRITE` | to go: TTB2 |
| PI | `boot` | to go: TTB2 |
| PI | `collector` | to go: TTB2 |
| PI | `fp_trap` | to go: TTB2 |
| PI | `other_kernel_thread` | to go: TTB2 |
| PI | `page_fault_full` | to go: TTB2 |
| PI | `return_tail` | to go: TTB2 |
| PI | `PROCESS_MAP` | to go: TTB2 |
| PI | `VMO_CREATE` | to go: TTB2 |
| TT | `CHANNEL_CALL` | to go: TTB1 |
| TT | `CHANNEL_CREATE` | to go: TTB1 |
| TT | `CHANNEL_READ` | to go: TTB1 |
| TT | `CHANNEL_READ_TXID` | to go: TTB1 |
| TT | `CHANNEL_WRITE` | to go: TTB1 |
| TT | `DEBUG_STAT` | to go: TTB1 |
| TT | `DEBUG_WRITE` | to go: TTB1 |
| TT | `EVENT_CREATE` | to go: TTB1 |
| TT | `EVENT_SIGNAL` | to go: TTB1 |
| TT | `EXCEPTION_RESUME` | to go: TTB1 |
| TT | `FUTEX_LOCK_PI` | to go: TTB1 |
| TT | `FUTEX_REQUEUE` | to go: TTB1 |
| TT | `FUTEX_UNLOCK_PI` | to go: TTB1 |
| TT | `FUTEX_WAIT` | to go: TTB1 |
| TT | `FUTEX_WAKE` | to go: TTB1 |
| TT | `HANDLE_CLOSE` | to go: TTB1 |
| TT | `HANDLE_DUPLICATE` | to go: TTB1 |
| TT | `HANDLE_REPLACE` | to go: TTB1 |
| TT | `HART_INFO` | to go: TTB1 |
| TT | `HART_SET_ONLINE` | to go: TTB1 |
| TT | `INTERRUPT_ACK` | to go: TTB1 |
| TT | `INTERRUPT_CREATE` | to go: TTB1 |
| TT | `INTERRUPT_DELIVER_HERE` | to go: TTB1 |
| TT | `IODOMAIN_CREATE` | to go: TTB1 |
| TT | `IODOMAIN_DESTROY` | to go: TTB1 |
| TT | `IODOMAIN_FAULT_READ` | to go: TTB1 |
| TT | `IODOMAIN_GRANT_VECTOR` | to go: TTB1 |
| TT | `IODOMAIN_MAP` | to go: TTB1 |
| TT | `IODOMAIN_UNMAP` | to go: TTB1 |
| TT | `JOB_CREATE` | to go: TTB1 |
| TT | `JOB_EXCEPTION_CHANNEL` | to go: TTB1 |
| TT | `JOB_KILL` | to go: TTB1 |
| TT | `JOB_SET_LIMITS` | to go: TTB1 |
| TT | `JOB_SET_NONPAGED` | to go: TTB1 |
| TT | `JOB_SET_SCHED` | to go: TTB1 |
| TT | `MEMORY_PRESSURE_CREATE` | to go: TTB1 |
| TT | `OBJECT_GET_INFO` | to go: TTB1 |
| TT | `OBJECT_SET_NAME` | to go: TTB1 |
| TT | `OBJECT_SIGNALS` | to go: TTB1 |
| TT | `OBJECT_WAIT` | to go: TTB1 |
| TT | `PAGER_CREATE` | to go: TTB1 |
| TT | `PAGER_CREATE_VMO` | to go: TTB1 |
| TT | `PAGER_FAIL` | to go: TTB1 |
| TT | `PAGER_QUERY_DIRTY` | to go: TTB1 |
| TT | `PAGER_SUPPLY` | to go: TTB1 |
| TT | `PAGER_WRITEBACK_BEGIN` | to go: TTB1 |
| TT | `PAGER_WRITEBACK_DONE` | to go: TTB1 |
| TT | `PORT_BIND` | to go: TTB1 |
| TT | `PORT_CREATE` | to go: TTB1 |
| TT | `PORT_QUEUE` | to go: TTB1 |
| TT | `PORT_REARM` | to go: TTB1 |
| TT | `PORT_UNBIND` | to go: TTB1 |
| TT | `PORT_WAIT_MANY` | to go: TTB1 |
| TT | `PROCESS_CLONE_HANDLES` | to go: TTB1 |
| TT | `PROCESS_CLONE_REGION` | to go: TTB1 |
| TT | `PROCESS_CREATE` | to go: TTB1 |
| TT | `PROCESS_EXCEPTION_CHANNEL` | to go: TTB1 |
| TT | `PROCESS_EXIT` | to go: TTB1 |
| TT | `PROCESS_KILL` | to go: TTB1 |
| TT | `PROCESS_MAP` | to go: TTB1 |
| TT | `PROCESS_MAP_INFO` | to go: TTB1 |
| TT | `PROCESS_PROTECT` | to go: TTB1 |
| TT | `PROCESS_RESUME` | to go: TTB1 |
| TT | `PROCESS_SELF` | to go: TTB1 |
| TT | `PROCESS_START` | to go: TTB1 |
| TT | `PROCESS_SUSPEND` | to go: TTB1 |
| TT | `PROCESS_SYNC_ICACHE` | to go: TTB1 |
| TT | `PROCESS_UNMAP` | to go: TTB1 |
| TT | `RESOURCE_DTB` | to go: TTB1 |
| TT | `RESOURCE_SWAP` | to go: TTB1 |
| TT | `SOCKET_CREATE` | to go: TTB1 |
| TT | `SOCKET_READ` | to go: TTB1 |
| TT | `SOCKET_SHUTDOWN` | to go: TTB1 |
| TT | `SOCKET_WRITE` | to go: TTB1 |
| TT | `SWAP_ATTACH` | to go: TTB1 |
| TT | `SWAP_DONE` | to go: TTB1 |
| TT | `SYSCALL_101` | to go: TTB1 |
| TT | `SYSCALL_103` | to go: TTB1 |
| TT | `SYSCALL_105` | to go: TTB1 |
| TT | `SYSCALL_11` | to go: TTB1 |
| TT | `SYSCALL_111` | to go: TTB1 |
| TT | `SYSCALL_113` | to go: TTB1 |
| TT | `SYSCALL_115` | to go: TTB1 |
| TT | `SYSCALL_121` | to go: TTB1 |
| TT | `SYSCALL_123` | to go: TTB1 |
| TT | `SYSCALL_124` | to go: TTB1 |
| TT | `SYSCALL_125` | to go: TTB1 |
| TT | `SYSCALL_126` | to go: TTB1 |
| TT | `SYSCALL_13` | to go: TTB1 |
| TT | `SYSCALL_14` | to go: TTB1 |
| TT | `SYSCALL_15` | to go: TTB1 |
| TT | `SYSCALL_16` | to go: TTB1 |
| TT | `SYSCALL_17` | to go: TTB1 |
| TT | `SYSCALL_18` | to go: TTB1 |
| TT | `SYSCALL_19` | to go: TTB1 |
| TT | `SYSCALL_2` | to go: TTB1 |
| TT | `SYSCALL_25` | to go: TTB1 |
| TT | `SYSCALL_26` | to go: TTB1 |
| TT | `SYSCALL_27` | to go: TTB1 |
| TT | `SYSCALL_28` | to go: TTB1 |
| TT | `SYSCALL_29` | to go: TTB1 |
| TT | `SYSCALL_3` | to go: TTB1 |
| TT | `SYSCALL_38` | to go: TTB1 |
| TT | `SYSCALL_40` | to go: TTB1 |
| TT | `SYSCALL_43` | to go: TTB1 |
| TT | `SYSCALL_45` | to go: TTB1 |
| TT | `SYSCALL_46` | to go: TTB1 |
| TT | `SYSCALL_48` | to go: TTB1 |
| TT | `SYSCALL_5` | to go: TTB1 |
| TT | `SYSCALL_50` | to go: TTB1 |
| TT | `SYSCALL_56` | to go: TTB1 |
| TT | `SYSCALL_58` | to go: TTB1 |
| TT | `SYSCALL_6` | to go: TTB1 |
| TT | `SYSCALL_60` | to go: TTB1 |
| TT | `SYSCALL_62` | to go: TTB1 |
| TT | `SYSCALL_63` | to go: TTB1 |
| TT | `SYSCALL_66` | to go: TTB1 |
| TT | `SYSCALL_7` | to go: TTB1 |
| TT | `SYSCALL_78` | to go: TTB1 |
| TT | `SYSCALL_8` | to go: TTB1 |
| TT | `SYSCALL_88` | to go: TTB1 |
| TT | `SYSCALL_9` | to go: TTB1 |
| TT | `SYSCALL_92` | to go: TTB1 |
| TT | `SYSCALL_94` | to go: TTB1 |
| TT | `SYSCALL_95` | to go: TTB1 |
| TT | `SYSCALL_98` | to go: TTB1 |
| TT | `SYSCALL_99` | to go: TTB1 |
| TT | `SYSTEM_SET_PLACEMENT` | to go: TTB1 |
| TT | `SYSTEM_SUSPEND` | to go: TTB1 |
| TT | `THREAD_EXIT` | to go: TTB1 |
| TT | `THREAD_INTERRUPT` | to go: TTB1 |
| TT | `THREAD_READ_STATE` | to go: TTB1 |
| TT | `THREAD_RESUME` | to go: TTB1 |
| TT | `THREAD_SET_SCHED` | to go: TTB1 |
| TT | `THREAD_SPAWN` | to go: TTB1 |
| TT | `THREAD_SUSPEND` | to go: TTB1 |
| TT | `THREAD_WRITE_STATE` | to go: TTB1 |
| TT | `THREAD_YIELD` | to go: TTB1 |
| TT | `TIMER_CANCEL` | to go: TTB1 |
| TT | `TIMER_CREATE` | to go: TTB1 |
| TT | `TIMER_SET` | to go: TTB1 |
| TT | `TIMER_TAKE` | to go: TTB1 |
| TT | `VMO_COMMIT` | to go: TTB1 |
| TT | `VMO_CREATE` | to go: TTB1 |
| TT | `VMO_CREATE_CHILD` | to go: TTB1 |
| TT | `VMO_CREATE_DMA_IN` | to go: TTB1 |
| TT | `VMO_CREATE_PHYSICAL` | to go: TTB1 |
| TT | `VMO_DECOMMIT` | to go: TTB1 |
| TT | `VMO_READ` | to go: TTB1 |
| TT | `VMO_SET_SIZE` | to go: TTB1 |
| TT | `VMO_WRITE` | to go: TTB1 |
| TT | `boot` | OD328 |
| TT | `call_tail_drain` | to go: TTB1 |
| TT | `collector` | to go: TTB1 |
| TT | `device_interrupt` | to go: TTB1 |
| TT | `fp_trap` | to go: TTB1 |
| TT | `idle` | to go: TTB1 |
| TT | `other_exception` | to go: TTB1 |
| TT | `other_kernel_thread` | OD328 |
| TT | `page_fault_full` | to go: TTB1 |
| TT | `page_fault_quiet` | to go: TTB1 |
| TT | `path_200` | OD328 |
| TT | `path_201` | OD328 |
| TT | `return_tail` | to go: TTB1 |
| TT | `switch_reap` | to go: TTB1 |
| TT | `timer_interrupt` | to go: TTB1 |
| KSTACK | `CHANNEL_CALL` | to go: MLK4 |
| KSTACK | `CHANNEL_WRITE` | to go: MLK4 |
| KSTACK | `DEBUG_STAT` | to go: MLK4 |
| KSTACK | `EVENT_CREATE` | to go: MLK4 |
| KSTACK | `FUTEX_LOCK_PI` | to go: MLK4 |
| KSTACK | `FUTEX_UNLOCK_PI` | to go: MLK4 |
| KSTACK | `FUTEX_WAIT` | to go: MLK4 |
| KSTACK | `HANDLE_CLOSE` | to go: MLK4 |
| KSTACK | `IODOMAIN_DESTROY` | to go: MLK4 |
| KSTACK | `JOB_KILL` | to go: MLK4 |
| KSTACK | `OBJECT_WAIT` | to go: MLK4 |
| KSTACK | `PORT_WAIT_MANY` | to go: MLK4 |
| KSTACK | `PROCESS_KILL` | to go: MLK4 |
| KSTACK | `PROCESS_MAP` | to go: MLK4 |
| KSTACK | `PROCESS_START` | to go: MLK4 |
| KSTACK | `THREAD_EXIT` | to go: MLK4 |
| KSTACK | `THREAD_SET_SCHED` | to go: MLK4 |
| KSTACK | `THREAD_SPAWN` | to go: MLK4 |
| KSTACK | `VMO_CREATE_CHILD` | to go: MLK4 |
| KSTACK | `boot` | OD328 |
| KSTACK | `collector` | to go: MLK4 |
| KSTACK | `device_interrupt` | to go: MLK4 |
| KSTACK | `fp_trap` | to go: MLK4 |
| KSTACK | `idle` | to go: MLK4 |
| KSTACK | `other_kernel_thread` | OD328 |
| KSTACK | `page_fault_full` | to go: MLK4 |
| KSTACK | `return_tail` | to go: MLK4 |
| KSTACK | `switch_reap` | to go: MLK4 |
| KSTACK | `timer_interrupt` | to go: MLK4 |
| IOMMU | `CHANNEL_READ` | to go: OD326 |
| IOMMU | `DEBUG_STAT` | to go: OD326 |
| IOMMU | `HANDLE_CLOSE` | to go: OD326 |
| IOMMU | `HANDLE_DUPLICATE` | to go: OD326 |
| IOMMU | `HART_SET_ONLINE` | to go: OD326 |
| IOMMU | `INTERRUPT_ACK` | to go: OD326 |
| IOMMU | `INTERRUPT_DELIVER_HERE` | to go: OD326 |
| IOMMU | `IODOMAIN_CREATE` | exception 3 |
| IOMMU | `IODOMAIN_DESTROY` | exception 3 |
| IOMMU | `IODOMAIN_FAULT_READ` | exception 3 |
| IOMMU | `IODOMAIN_GRANT_VECTOR` | exception 3 |
| IOMMU | `IODOMAIN_MAP` | exception 3 |
| IOMMU | `IODOMAIN_UNMAP` | exception 3 |
| IOMMU | `JOB_KILL` | to go: OD326 |
| IOMMU | `OBJECT_GET_INFO` | to go: OD326 |
| IOMMU | `OBJECT_SIGNALS` | to go: OD326 |
| IOMMU | `OBJECT_WAIT` | to go: OD326 |
| IOMMU | `PORT_CREATE` | to go: OD326 |
| IOMMU | `PORT_UNBIND` | to go: OD326 |
| IOMMU | `PORT_WAIT_MANY` | to go: OD326 |
| IOMMU | `PROCESS_EXIT` | to go: OD326 |
| IOMMU | `PROCESS_KILL` | to go: OD326 |
| IOMMU | `PROCESS_MAP` | to go: OD326 |
| IOMMU | `PROCESS_SELF` | to go: OD326 |
| IOMMU | `boot` | OD328 |
| IOMMU | `call_tail_drain` | to go: OD326 |
| IOMMU | `collector` | to go: OD326 |
| IOMMU | `device_interrupt` | exception 3 |
| IOMMU | `page_fault_full` | to go: OD326 |
| IOMMU | `return_tail` | to go: OD326 |
| SLOTGROW | `CHANNEL_CREATE` | exception 1 |
| SLOTGROW | `EVENT_CREATE` | exception 1 |
| SLOTGROW | `INTERRUPT_CREATE` | exception 1 |
| SLOTGROW | `IODOMAIN_CREATE` | exception 1 |
| SLOTGROW | `JOB_CREATE` | exception 1 |
| SLOTGROW | `MEMORY_PRESSURE_CREATE` | exception 1 |
| SLOTGROW | `PAGER_CREATE` | exception 1 |
| SLOTGROW | `PAGER_CREATE_VMO` | exception 1 |
| SLOTGROW | `PORT_CREATE` | exception 1 |
| SLOTGROW | `PROCESS_CREATE` | exception 1 |
| SLOTGROW | `PROCESS_SELF` | exception 1 |
| SLOTGROW | `SOCKET_CREATE` | exception 1 |
| SLOTGROW | `THREAD_SPAWN` | exception 1 |
| SLOTGROW | `TIMER_CREATE` | exception 1 |
| SLOTGROW | `VMO_CREATE` | exception 1 |
| SLOTGROW | `VMO_CREATE_CHILD` | exception 1 |
| SLOTGROW | `VMO_CREATE_DMA_IN` | exception 1 |
| SLOTGROW | `VMO_CREATE_PHYSICAL` | exception 1 |
| SLOTGROW | `boot` | exception 1 |
| FRAME | `CHANNEL_CALL` | to go: MLK1 |
| FRAME | `CHANNEL_CREATE` | to go: MLK1 |
| FRAME | `CHANNEL_READ` | to go: MLK1 |
| FRAME | `CHANNEL_READ_TXID` | to go: MLK1 |
| FRAME | `CHANNEL_WRITE` | to go: MLK1 |
| FRAME | `DEBUG_STAT` | to go: MLK1 |
| FRAME | `DEBUG_WRITE` | to go: MLK1 |
| FRAME | `EVENT_CREATE` | to go: MLK1 |
| FRAME | `FUTEX_LOCK_PI` | to go: MLK1 |
| FRAME | `FUTEX_REQUEUE` | to go: MLK1 |
| FRAME | `FUTEX_UNLOCK_PI` | to go: MLK1 |
| FRAME | `FUTEX_WAIT` | to go: MLK1 |
| FRAME | `HANDLE_CLOSE` | to go: MLK1 |
| FRAME | `HANDLE_DUPLICATE` | to go: MLK1 |
| FRAME | `HART_SET_ONLINE` | to go: MLK1 |
| FRAME | `INTERRUPT_ACK` | to go: MLK1 |
| FRAME | `INTERRUPT_DELIVER_HERE` | to go: MLK1 |
| FRAME | `IODOMAIN_CREATE` | to go: MLK1 |
| FRAME | `IODOMAIN_DESTROY` | to go: MLK1 |
| FRAME | `IODOMAIN_FAULT_READ` | to go: MLK1 |
| FRAME | `IODOMAIN_GRANT_VECTOR` | to go: MLK1 |
| FRAME | `IODOMAIN_MAP` | to go: MLK1 |
| FRAME | `IODOMAIN_UNMAP` | to go: MLK1 |
| FRAME | `JOB_CREATE` | to go: MLK1 |
| FRAME | `JOB_KILL` | to go: MLK1 |
| FRAME | `JOB_SET_LIMITS` | to go: MLK1 |
| FRAME | `OBJECT_GET_INFO` | to go: MLK1 |
| FRAME | `OBJECT_SET_NAME` | to go: MLK1 |
| FRAME | `OBJECT_SIGNALS` | to go: MLK1 |
| FRAME | `OBJECT_WAIT` | to go: MLK1 |
| FRAME | `PAGER_QUERY_DIRTY` | to go: MLK1 |
| FRAME | `PAGER_SUPPLY` | to go: MLK1 |
| FRAME | `PORT_BIND` | to go: MLK1 |
| FRAME | `PORT_CREATE` | to go: MLK1 |
| FRAME | `PORT_UNBIND` | to go: MLK1 |
| FRAME | `PORT_WAIT_MANY` | to go: MLK1 |
| FRAME | `PROCESS_CLONE_REGION` | to go: MLK1 |
| FRAME | `PROCESS_CREATE` | to go: MLK1 |
| FRAME | `PROCESS_EXIT` | to go: MLK1 |
| FRAME | `PROCESS_KILL` | to go: MLK1 |
| FRAME | `PROCESS_MAP` | to go: MLK1 |
| FRAME | `PROCESS_MAP_INFO` | to go: MLK1 |
| FRAME | `PROCESS_PROTECT` | to go: MLK1 |
| FRAME | `PROCESS_SELF` | to go: MLK1 |
| FRAME | `PROCESS_START` | to go: MLK1 |
| FRAME | `PROCESS_UNMAP` | to go: MLK1 |
| FRAME | `SOCKET_CREATE` | to go: MLK1 |
| FRAME | `SOCKET_READ` | to go: MLK1 |
| FRAME | `SOCKET_WRITE` | to go: MLK1 |
| FRAME | `SWAP_ATTACH` | to go: MLK1 |
| FRAME | `SWAP_DONE` | to go: MLK1 |
| FRAME | `THREAD_EXIT` | to go: MLK1 |
| FRAME | `THREAD_READ_STATE` | to go: MLK1 |
| FRAME | `THREAD_SPAWN` | to go: MLK1 |
| FRAME | `THREAD_WRITE_STATE` | to go: MLK1 |
| FRAME | `THREAD_YIELD` | to go: MLK1 |
| FRAME | `TIMER_SET` | to go: MLK1 |
| FRAME | `VMO_COMMIT` | to go: MLK1 |
| FRAME | `VMO_CREATE` | to go: MLK1 |
| FRAME | `VMO_CREATE_DMA_IN` | to go: MLK1 |
| FRAME | `VMO_DECOMMIT` | to go: MLK1 |
| FRAME | `VMO_READ` | to go: MLK1 |
| FRAME | `VMO_SET_SIZE` | to go: MLK1 |
| FRAME | `VMO_WRITE` | to go: MLK1 |
| FRAME | `boot` | OD328 |
| FRAME | `call_tail_drain` | to go: MLK1 |
| FRAME | `collector` | to go: MLK1 |
| FRAME | `fp_trap` | to go: MLK1 |
| FRAME | `idle` | to go: MLK1 |
| FRAME | `other_kernel_thread` | OD328 |
| FRAME | `page_fault_full` | to go: MLK1 |
| FRAME | `page_fault_quiet` | to go: MLK1 |
| FRAME | `return_tail` | to go: MLK1 |
| HEAP | `CHANNEL_CALL` | to go: MLK4 |
| HEAP | `CHANNEL_CREATE` | to go: MLK4 |
| HEAP | `CHANNEL_READ` | to go: MLK4 |
| HEAP | `CHANNEL_WRITE` | to go: MLK4 |
| HEAP | `DEBUG_STAT` | to go: MLK4 |
| HEAP | `DEBUG_WRITE` | to go: MLK4 |
| HEAP | `EVENT_CREATE` | to go: MLK4 |
| HEAP | `FUTEX_LOCK_PI` | to go: MLK4 |
| HEAP | `FUTEX_REQUEUE` | to go: MLK4 |
| HEAP | `FUTEX_WAIT` | to go: MLK4 |
| HEAP | `FUTEX_WAKE` | to go: MLK4 |
| HEAP | `HANDLE_CLOSE` | to go: MLK4 |
| HEAP | `HANDLE_DUPLICATE` | to go: MLK4 |
| HEAP | `IODOMAIN_CREATE` | to go: MLK4 |
| HEAP | `IODOMAIN_DESTROY` | to go: MLK4 |
| HEAP | `JOB_CREATE` | to go: MLK4 |
| HEAP | `JOB_EXCEPTION_CHANNEL` | to go: MLK4 |
| HEAP | `JOB_KILL` | to go: MLK4 |
| HEAP | `JOB_SET_LIMITS` | to go: MLK4 |
| HEAP | `OBJECT_GET_INFO` | to go: MLK4 |
| HEAP | `OBJECT_SIGNALS` | to go: MLK4 |
| HEAP | `OBJECT_WAIT` | to go: MLK4 |
| HEAP | `PAGER_CREATE` | to go: MLK4 |
| HEAP | `PAGER_QUERY_DIRTY` | to go: MLK4 |
| HEAP | `PORT_BIND` | to go: MLK4 |
| HEAP | `PORT_CREATE` | to go: MLK4 |
| HEAP | `PORT_QUEUE` | to go: MLK4 |
| HEAP | `PORT_UNBIND` | to go: MLK4 |
| HEAP | `PORT_WAIT_MANY` | to go: MLK4 |
| HEAP | `PROCESS_CLONE_HANDLES` | to go: MLK4 |
| HEAP | `PROCESS_CLONE_REGION` | to go: MLK4 |
| HEAP | `PROCESS_CREATE` | to go: MLK4 |
| HEAP | `PROCESS_EXCEPTION_CHANNEL` | to go: MLK4 |
| HEAP | `PROCESS_EXIT` | to go: MLK4 |
| HEAP | `PROCESS_KILL` | to go: MLK4 |
| HEAP | `PROCESS_MAP` | to go: MLK4 |
| HEAP | `PROCESS_SELF` | to go: MLK4 |
| HEAP | `PROCESS_START` | to go: MLK4 |
| HEAP | `PROCESS_UNMAP` | to go: MLK4 |
| HEAP | `SOCKET_CREATE` | to go: MLK4 |
| HEAP | `SOCKET_READ` | to go: MLK4 |
| HEAP | `SOCKET_WRITE` | to go: MLK4 |
| HEAP | `SWAP_DONE` | to go: MLK4 |
| HEAP | `THREAD_EXIT` | to go: MLK4 |
| HEAP | `THREAD_SPAWN` | to go: MLK4 |
| HEAP | `THREAD_YIELD` | to go: MLK4 |
| HEAP | `TIMER_CREATE` | to go: MLK4 |
| HEAP | `VMO_COMMIT` | to go: MLK4 |
| HEAP | `VMO_CREATE` | to go: MLK4 |
| HEAP | `VMO_CREATE_CHILD` | to go: MLK4 |
| HEAP | `VMO_CREATE_DMA_IN` | to go: MLK4 |
| HEAP | `VMO_DECOMMIT` | to go: MLK4 |
| HEAP | `VMO_READ` | to go: MLK4 |
| HEAP | `VMO_SET_SIZE` | to go: MLK4 |
| HEAP | `VMO_WRITE` | to go: MLK4 |
| HEAP | `boot` | OD328 |
| HEAP | `call_tail_drain` | to go: MLK4 |
| HEAP | `collector` | to go: MLK4 |
| HEAP | `device_interrupt` | to go: MLK4 |
| HEAP | `fp_trap` | to go: MLK4 |
| HEAP | `idle` | to go: MLK4 |
| HEAP | `other_kernel_thread` | OD328 |
| HEAP | `page_fault_full` | to go: MLK4 |
| HEAP | `page_fault_quiet` | to go: MLK4 |
| HEAP | `return_tail` | to go: MLK4 |
| HEAP | `timer_interrupt` | to go: MLK4 |
| HEAP | `IODOMAIN_MAP` | to go: MLK4 |
| HEAP | `IODOMAIN_UNMAP` | to go: MLK4 |
| HEAP | `IODOMAIN_GRANT_VECTOR` | to go: MLK4 |
| PALLOC | `CHANNEL_CALL` | to go: MLK2 |
| PALLOC | `CHANNEL_CREATE` | to go: MLK2 |
| PALLOC | `CHANNEL_READ` | to go: MLK2 |
| PALLOC | `CHANNEL_WRITE` | to go: MLK2 |
| PALLOC | `DEBUG_STAT` | to go: MLK2 |
| PALLOC | `DEBUG_WRITE` | to go: MLK2 |
| PALLOC | `EVENT_CREATE` | to go: MLK2 |
| PALLOC | `FUTEX_LOCK_PI` | to go: MLK2 |
| PALLOC | `FUTEX_REQUEUE` | to go: MLK2 |
| PALLOC | `FUTEX_WAIT` | to go: MLK2 |
| PALLOC | `FUTEX_WAKE` | to go: MLK2 |
| PALLOC | `HANDLE_CLOSE` | to go: MLK2 |
| PALLOC | `HANDLE_DUPLICATE` | to go: MLK2 |
| PALLOC | `IODOMAIN_CREATE` | to go: MLK2 |
| PALLOC | `IODOMAIN_DESTROY` | to go: MLK2 |
| PALLOC | `IODOMAIN_GRANT_VECTOR` | to go: MLK2 |
| PALLOC | `IODOMAIN_MAP` | to go: MLK2 |
| PALLOC | `IODOMAIN_UNMAP` | to go: MLK2 |
| PALLOC | `JOB_CREATE` | to go: MLK2 |
| PALLOC | `JOB_EXCEPTION_CHANNEL` | to go: MLK2 |
| PALLOC | `JOB_KILL` | to go: MLK2 |
| PALLOC | `JOB_SET_LIMITS` | to go: MLK2 |
| PALLOC | `OBJECT_GET_INFO` | to go: MLK2 |
| PALLOC | `OBJECT_SIGNALS` | to go: MLK2 |
| PALLOC | `OBJECT_WAIT` | to go: MLK2 |
| PALLOC | `PAGER_CREATE` | to go: MLK2 |
| PALLOC | `PAGER_QUERY_DIRTY` | to go: MLK2 |
| PALLOC | `PORT_BIND` | to go: MLK2 |
| PALLOC | `PORT_CREATE` | to go: MLK2 |
| PALLOC | `PORT_QUEUE` | to go: MLK2 |
| PALLOC | `PORT_UNBIND` | to go: MLK2 |
| PALLOC | `PORT_WAIT_MANY` | to go: MLK2 |
| PALLOC | `PROCESS_CLONE_HANDLES` | to go: MLK2 |
| PALLOC | `PROCESS_CLONE_REGION` | to go: MLK2 |
| PALLOC | `PROCESS_CREATE` | to go: MLK2 |
| PALLOC | `PROCESS_EXCEPTION_CHANNEL` | to go: MLK2 |
| PALLOC | `PROCESS_EXIT` | to go: MLK2 |
| PALLOC | `PROCESS_KILL` | to go: MLK2 |
| PALLOC | `PROCESS_MAP` | to go: MLK2 |
| PALLOC | `PROCESS_SELF` | to go: MLK2 |
| PALLOC | `PROCESS_START` | to go: MLK2 |
| PALLOC | `PROCESS_UNMAP` | to go: MLK2 |
| PALLOC | `SOCKET_CREATE` | to go: MLK2 |
| PALLOC | `SOCKET_READ` | to go: MLK2 |
| PALLOC | `SOCKET_WRITE` | to go: MLK2 |
| PALLOC | `SWAP_DONE` | to go: MLK2 |
| PALLOC | `THREAD_EXIT` | to go: MLK2 |
| PALLOC | `THREAD_SPAWN` | to go: MLK2 |
| PALLOC | `THREAD_YIELD` | to go: MLK2 |
| PALLOC | `TIMER_CREATE` | to go: MLK2 |
| PALLOC | `VMO_COMMIT` | to go: MLK2 |
| PALLOC | `VMO_CREATE` | to go: MLK2 |
| PALLOC | `VMO_CREATE_CHILD` | to go: MLK2 |
| PALLOC | `VMO_CREATE_DMA_IN` | to go: MLK2 |
| PALLOC | `VMO_DECOMMIT` | to go: MLK2 |
| PALLOC | `VMO_READ` | to go: MLK2 |
| PALLOC | `VMO_SET_SIZE` | to go: MLK2 |
| PALLOC | `VMO_WRITE` | to go: MLK2 |
| PALLOC | `boot` | OD328 |
| PALLOC | `call_tail_drain` | to go: MLK2 |
| PALLOC | `collector` | to go: MLK2 |
| PALLOC | `fp_trap` | to go: MLK2 |
| PALLOC | `idle` | to go: MLK2 |
| PALLOC | `other_kernel_thread` | OD328 |
| PALLOC | `page_fault_full` | to go: MLK2 |
| PALLOC | `page_fault_quiet` | to go: MLK2 |
| PALLOC | `return_tail` | to go: MLK2 |
| ENTROPY | `PROCESS_CREATE` | to go: MLK4 |
| ENTROPY | `PROCESS_MAP` | to go: MLK4 |
| ENTROPY | `PROCESS_START` | to go: MLK4 |
| ENTROPY | `boot` | OD328 |
| ENTROPY | `other_kernel_thread` | OD328 |
| UART | `DEBUG_STAT` | exception 3 |
| UART | `DEBUG_WRITE` | exception 3 |
| UART | `boot` | exception 3 |
| UART | `device_interrupt` | exception 3 |
| UART | `idle` | exception 3 |
| SLOTLIST | `CHANNEL_CREATE` | exception 1 |
| SLOTLIST | `EVENT_CREATE` | exception 1 |
| SLOTLIST | `INTERRUPT_CREATE` | exception 1 |
| SLOTLIST | `IODOMAIN_CREATE` | exception 1 |
| SLOTLIST | `JOB_CREATE` | exception 1 |
| SLOTLIST | `MEMORY_PRESSURE_CREATE` | exception 1 |
| SLOTLIST | `PAGER_CREATE` | exception 1 |
| SLOTLIST | `PAGER_CREATE_VMO` | exception 1 |
| SLOTLIST | `PORT_CREATE` | exception 1 |
| SLOTLIST | `PROCESS_CREATE` | exception 1 |
| SLOTLIST | `PROCESS_SELF` | exception 1 |
| SLOTLIST | `SOCKET_CREATE` | exception 1 |
| SLOTLIST | `THREAD_SPAWN` | exception 1 |
| SLOTLIST | `TIMER_CREATE` | exception 1 |
| SLOTLIST | `VMO_CREATE` | exception 1 |
| SLOTLIST | `VMO_CREATE_CHILD` | exception 1 |
| SLOTLIST | `VMO_CREATE_DMA_IN` | exception 1 |
| SLOTLIST | `VMO_CREATE_PHYSICAL` | exception 1 |
| SLOTLIST | `boot` | exception 1 |

## Take sites

| Class | Entry points | Sites |
|---|---|---|
| OBJ0 | `LOCK.lock@kernel/src/bkl.rs`, `LOCK.try_lock@kernel/src/bkl.rs`, `bkl::lock`, `bkl::try_lock`, `bkl::ensure`, `bkl::in_trap`, `bkl::in_trap_uncharged`, `bkl::reacquire`, `bkl::section`, `with_state`, `any_state`, `locked_state`, `with_caller`, `with_caller_opt`, `range_section`, `reclaim_section`, `large_section_asking`, `copy_section`, `in_process`, `in_process_mem`, `in_process_mem_no_table`, `enter@kernel/src/user/fence.rs`, `.obj@ksys/src/iodomain.rs`, `.obj_iommu@ksys/src/iodomain.rs` | 324 |
| COLLECTOR | `PASS.lock@kernel/src/user/collector.rs`, `with_pass` | 4 |
| AIA | `TABLE_LOCK.lock@riscv64/aia.rs`, `with_table@riscv64/aia.rs`, `aia::with_irq`, `with_irq@riscv64/aia.rs` | 20 |
| VMOSTORE | `STORE.lock@kernel/src/vmofam.rs`, `STORE.try_lock@kernel/src/vmofam.rs`, `vmofam::audit`, `vmofam::each_family`, `audit@kernel/src/vmofam.rs`, `each_family@kernel/src/vmofam.rs` | 22 |
| JOBS | `JOBS.lock@kernel/src/kmem.rs`, `JOBS.try_lock@kernel/src/kmem.rs`, `jobs_lock`, `kmem::jobs`, `jobs@kernel/src/kmem.rs`, `get_or_insert_with(jobs)`, `lazy_jobs` | 80 |
| PI | `PI.lock@kernel/src/thread.rs`, `PI.try_lock@kernel/src/thread.rs`, `pi_op@kernel/src/thread.rs`, `thread::pi_op`, `pi_op_changes` | 18 |
| TT | `KERNEL.lock@kernel/src/thread.rs`, `KERNEL.try_lock@kernel/src/thread.rs`, `kernel@kernel/src/thread.rs`, `self.table.lock@kernel/src/thread.rs`, `.table@kcore/src/sched_smp.rs`, `thread::wait_until`, `wait_until@kernel/src/thread.rs` | 44 |
| KSTACK | `SLOTS.lock@kernel/src/kstack.rs`, `slots@kernel/src/kstack.rs`, `KPT.lock`, `KASPACE.lock` | 26 |
| IOMMU | `STATE.lock@riscv64/iommu.rs`, `STATE.try_lock@riscv64/iommu.rs`, `locked@riscv64/iommu.rs`, `self.get@riscv64/iommu.rs`, `.obj_iommu@ksys/src/iodomain.rs`, `.frame@ksys/src/iodomain.rs`, `.iommu@ksys/src/iodomain.rs` | 37 |
| SLOTGROW | `self.grow.lock@klock/src/slotpool.rs` | 1 |
| FRAME | `FRAMES.lock@kernel/src/kmem.rs`, `FRAMES.try_lock@kernel/src/kmem.rs`, `FrameHeld::take_counted`, `kmem::frames`, `frames@kernel/src/kmem.rs`, `.frame@ksys/src/iodomain.rs` | 41 |
| HEAP | `HEAPS.lock@kernel/src/heap.rs`, `with_heaps@kernel/src/heap.rs`, `heap::locked`, `locked@kernel/src/heap.rs` | 19 |
| PALLOC | `PALLOC.lock@kernel/src/kmem.rs`, `with_leaf@kernel/src/kmem.rs` | 17 |
| ENTROPY | `POOL.lock@kernel/src/entropy.rs` | 3 |
| UART | `with_uart@kernel/src/console.rs` | 4 |
| SLOTLIST | `self.list.lock@klock/src/slotpool.rs` | 9 |
