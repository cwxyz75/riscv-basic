# The lock allow-list (LA2, OD326 (3), OD328)

**Reference document, changed in place with the code.** It is the allow-list of SCHED-SMP-SPEC's amendment of 2026-12-07 (g): for every class with one
instance or a fixed handful, the paths that may take it outside a refill. `scripts/lock_census.py` parses the two tables below; nothing else in this file
is read. The census it is checked against is `docs/reference/TEST-TOOLS.md`'s "lock census" (LA1, OD327).

## What it is checked against

- **`scripts/lock_census.py check`** runs on every boot that has `census=on`: `scripts/os_boot_test.py` calls it on the `LOCKCENSUS` lines of each boot of its main run
  (`keep_census`; not the `--neg` and expect-panic boots: kernels built with a mechanism off or to fail, whose census means nothing), so every smoke job that boots user code runs it, the epic gate's and `make epic-bisect`'s included, and it can also be run by hand on a
  census artifact (`scripts/lock_census.py check census.txt`). A (class, path) pair of a covered class with `takes > 0` that the Allowed table does not name
  fails the boot, and the failure names the pair, its takes and the path's entries. The failure is one block per pair: class, path, takes, the `file:function` sites of the class's entry points, the row to add and the rule (a new take goes back to the change that made it). A change that touches kernel locking runs this check on its own boot before its PR is opened (`TESTING.md` rule 4). A census with no `LOCKCENSUS end` line fails too. Takes in the census's
  `refill` column (exception 1: a per-hart cache's refill or drain) are not checked. **The harness checks with `--strict`** (ODL3, the epic gate's form; by hand:
  `scripts/lock_census.py check --strict census.txt`): a list with a row labelled `to go:` fails, whatever the census shows.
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
  own state, 3 a lock per hardware unit, 4 an administrative call) or an OD number. Every row has one; an empty cell fails the check. **No row is `to go:`**
  (ODL3): the program that removed the takes a ticket was to remove has ended (OD326 (7)), the script still parses the label and `--strict`, which the gate
  uses, refuses it. `TT` is kept only for the paths that insert or remove a thread's record (`OD315 (8)`, TTB1).
- The rows' class and path are the census's: a class in upper case, a path as the kernel prints it (`DEBUG_WRITE`, `timer_interrupt`, `SYSCALL_n` for a
  call number with no name, `path_200` and `path_201` for the kernel test `census_path_survives_a_switch`, which `census_reap_has_its_own_path` uses too; no row names them).
- **`exception 1` on `SLOTGROW` and `SLOTLIST`**: the shared slot list is taken only to refill or drain a hart's cache of slots, to grow the table by a chunk
  (which refills), or by a hart that has no cache yet (boot). The census counts the growth's takes and the boot's in `takes`, not in `refill`, because
  `klock::slotpool` raises the refill flag around the cache's own refill and drain alone, so these rows say what they are rather than hide in the unchecked column.
- **`OD328` rows** are the takes of the boot path (one hart, before any user code, not a path a program's steady-state work reaches) and of the self-tests' own
  kernel threads (`other_kernel_thread`; the rows of the kernel test's `path_200` and `path_201` went with ODL3: nothing on them takes a covered lock outside a refill). The old global lock `OBJ0` is deleted, not narrowed (ODL1),
  and so is its class (ODL2): a census line, a row or a Sites row that names it is refused.
- **The classes covered**: `COLLECTOR`, `AIA`, `VMOSTORE`, `TT` (one instance per shard of the thread table since TTB1), `KSTACK`, `IOMMU`, `SLOTGROW`, `FRAME`, `HEAP`,
  `PALLOC`, `ENTROPY`, `UART`, `SLOTLIST`. The per-instance classes (`HT`, `THREAD` (per thread, TTB3), `PI` (per thread, TTB2, OD352: a node and a lock in the thread's record, an edge under two of them, ascending), `OBJ`, `PORTQ`, `TIMERQ`, `AS`, `FUTEX`, `VMO`, `RQ`, and `JOB`, one per job record since LGS3, OD342) are in the
  census and not here. `JOBS`, the one ledger lock, was deleted by LGS3 (OD342) with its 92 rows and its Sites row: a charge or credit is the ledger's
  atomics (LGS1), and a job's own record is under its own `JOB`.
- **Entry points** (the Sites table) are written in backticks. A name is a call (`STATE.lock` matches `STATE.lock(`, a turbofish allowed); a text with a
  parenthesis in it is taken literally; `@suffix` limits it to the files whose path ends with the suffix (a name that is common elsewhere, a lock static of
  one file). They are the lock statics' own `.lock(` and `.try_lock(`, and every function that returns a guard or runs a closure under the lock. A function
  that is handed on as a value (`get_or_insert_with(jobs)`) is its own entry.
- SLOTGROW, SLOTLIST (exception 1) and COLLECTOR (exception 2) also have rows for every creating call that the code already lets reach them, whether or not the checkpoint run did (`is_creating` in `trap.rs` for the collector's help; every call that allocates a slot for the others).
- **`CLOCK_CREATE` has the `COLLECTOR` row of a creating call** (CLK1, OD518 (6); seen in its one-hart census boot, 9 takes in 11 entries, all refusals at a limit): a creation short of objects helps a running pass by one slice and is made again (KERNEL-V1-SPEC, the amendments of 2026-12-05), as `EVENT_CREATE` and `TIMER_CREATE` do; `exception 2`.
- **The creating calls that had no `SLOTGROW` and `SLOTLIST` rows** (SIO4 follow-up, by the rule above). Seen once: `JOB_EXCEPTION_CHANNEL`, 1 take of each in 59,700 entries, in a local four-hart boot of the suite that made and closed job channels 150 times (`klock::slotpool::grow_one`: the object table took another chunk under the call that asked for the two channel ends). Read in the code, not seen: `PROCESS_EXCEPTION_CHANNEL` (the same code), `EXCEPTION_RESUME` (`room_refill` may make a thread's object), `IODOMAIN_GRANT_VECTOR` (`grant_attach`: the vector object), `RESOURCE_DTB` (`vmo_view_object`) `RESOURCE_SWAP` (the swap object), and the paths that make a thread's object for an exception room: `PROCESS_START` (`spawn_room`, in a covered job), `object_cleanup` (`exception_gone`) and the fault paths `page_fault_full` and `other_exception` (`offer`).
- **`VMO_READ_ASYNC` has `SLOTGROW` and `SLOTLIST` rows from the call's first run (AVR2)**: it makes an object (the read request) and so takes a slot from the hart's cache, which refills from the shared list and grows the table by a chunk when the list is empty (the same take `VMO_CREATE` makes; seen in the targeted four-hart boot of the request tests: 156 takes of each in 10,352 entries, where the quota test made 10,000 requests). `exception 1`, as every creating call's; the call takes no other covered lock.
- **`THREAD_SELF` had no `SLOTGROW` and `SLOTLIST` rows** (SGN1's new call; gate run 52836436779 on `epic/signals` at b0d352698, `kernel (smoke m)`: 1 take of each in 453 entries of the path; `klock::slotpool::grow_one`). A thread with no object is given one (`ksys::thread::thread_self`, `make_own`, `ipc::thread_object_create_in`), so the call takes a slot from the hart's cache, whose refill grows the shared list by a chunk when the table is full: the take every creating call makes. It is the only creating call the signals epic added; no call it changed makes an object that did not before.
- **`PROCESS_CLONE_REGION` had no `SLOTGROW` and `SLOTLIST` rows** (the combined epic libc-limits' gate, run 49976775856, smoke a: 1 take of each in 2,906 entries of the path; `klock::slotpool::grow_one`). A grow-down stack's clone makes a RESERVE VMO for the gap below the cloned part (`ksys::proc::clone_do`, `clone_grown`, `clone_fresh_reserve`, then `vmofam::new_family`, `Famtab::reserve`, `SlotPool::take`; KLIM4, #1141): a new family takes a tag from the hart's cache, and a refill that finds the shared list empty grows the table by a chunk, so the growth lands on whichever creating call asks when the table is full (the SNAPSHOT child itself is made in its source's family and takes no tag). By the rule above, rows were owed from KLIM4 on: a take the code already made and no run had reached, `exception 1`. The epic did not add it: `klock/src/slotpool.rs`, `clone_fresh_reserve` and `clone_source` are unchanged (its changes in `ksys/src/proc.rs` are the table rounds of T372, and one RETRY check at the top of `clone_do` that returns before anything is created; its only change in `klock` is one line of `aslock.rs`).
- **`FILE_CREATE` had no `SLOTGROW` and `SLOTLIST` rows** (STR10 part 2a, the one-hart boot of the slice that holds `a_read_only_open_cannot_write`: 1 take of each in 2 entries of the path; `klock::slotpool::grow_one`). `fsd` makes a File for each lender it keeps (`file_create` of the file's maker, STR17's shape, as `memfsd` does); a File is an object, so the call takes a slot from the hart's cache, whose refill finds the shared list empty when the table is full and grows it by a chunk (the same take `VMO_CREATE` and every other creating call makes). By the rule above, rows were owed from STR17 on: a take the code already made and no run had reached (`memfsd`'s lenders are made at the first open of a file, in boots whose tables had room), `exception 1`. `klock/src/slotpool.rs` and `ksys` are unchanged by STR10.
- **`STREAM_CREATE`, `FILE_COPY` and `VMO_CREATE_MAKER` had no `SLOTGROW` and `SLOTLIST` rows** (STR24, found by the one-hart boot of the slice that holds `a_cut_under_a_forked_private_mapping`: `STREAM_CREATE`, 1 take of each in 4 entries of the path; `klock::slotpool::grow_one`; the other two are the same take by the same rule, `FILE_COPY` making a File and `VMO_CREATE_MAKER` an object, and no run had reached them). A stream, a File and a maker are objects, so each call takes a slot from the hart's cache, whose refill grows the shared list by a chunk when the table is full (the take `VMO_CREATE` and every other creating call makes), `exception 1`. Nothing in STR24 adds the take; `klock/src/slotpool.rs` is unchanged.
- **`switch_reap`** (a path of its own, `census::path::SWITCH_REAP`): the work a context switch does after it, on whichever thread resumed: `thread::switch_done` (the scheduler's home lookup, `home_of`, a lock-free read since TTB1) and `thread::reap_prev`, which frees the detached thread the hart replaced (`reap_if_dead`, `drop_reaped`, the drop of its `KThread`). Run 47968164690 of the epic PR #910 charged the reap to the path of the resumed thread (`KSTACK` on `PROCESS_CREATE`, `PROCESS_UNMAP` and `PROCESS_EXIT` in three jobs), so a take of the switch looked like a take of a system call. Its takes, by reading the code: `TT`, one shard's lock, only where a detached thread that has exited is removed (`reap_thread`: the check that asks whether there is one is an epoch read of the thread's record and takes none, TTB1, OD315 (8)); since MLK4 `Drop for KStack` gives the slot to the hart's cache and takes no `KSTACK` (a drain of a full cache is the refill column). The blocks it frees are small (a thread's table node and context are under the heap's 2048-byte slab limit, `slab::MAX_SMALL`: `KERNEL_THREAD_BYTES` is 1024 for both), so they go to the hart's magazine and `HEAP` and `PALLOC` are taken only in a drain, which is the refill column. The `TT` row stays as the reap's own take (OD315 (8)); the `KSTACK` row went with `MLK4`.
- **`call_tail_drain`** (**deleted in OMM4**: the drain and the notices are the memory worker's, below; the record of the path follows) (a path of its own, `census::path::CALL_TAIL_DRAIN`): the deferred work at the tail of a call or fault, which is other calls' work run on whichever call is current: since ODV1 only the memory's, in `calls::cow_sync` `drain_dying` (the pages of VMOs that other calls closed, `vmofam::drain_step`) and `send_notices` (the pagers' dirty hints). `copy_sync` is the thread's own copies and stays on the call's path. Run 47968164690 (the epic PR #910) found these takes on call paths (`IOMMU` and `AIA` on `VMO_READ`, `VMOSTORE` on `JOB_CREATE`; the `VMOSTORE` takes on `IODOMAIN_GRANT_VECTOR` are the call's own, below). Rows by class, with the site: `OBJ0` (gone with ODV3: `Kenv`'s sections in `iommu.rs` run over the call's context, `user::DevCx`, and take the caller's table and each object's own lock), `AIA` (`Kenv::irq`, `irq_iommu`: `aia::with_irq`), `IOMMU` (`Kenv::locked`, `LazyIommu`, the `STATE.lock()` that ends `drain`), `VMOSTORE` (`Kenv::obj`, `mem`: `vmofam::Session::call`; `vmofam::drain_step`'s `STORE.lock()`), `FRAME` (`Kenv::frame`, `iommu`, the sessions' tails: its rows went with MLK1, which made the frame operations a lock-free view, `kmem::frame_ops`), `HEAP` (`heap::at_jobs` under every `kmem::jobs` and `heap::at_section_end` at a session's end: since LGS2, OD341, neither takes `HEAP`, `debug_stat` 354; the rows went with `MLK4`), `PALLOC` (the frames those and the drain give back: `kmem::set_heap_drawn`, `frame_free_sole`), and `TT` (`thread::pick_next`: a switch inside the drain, at the end of the outermost `bkl::section` of a legacy call or at `Kenv::relax`'s `irq::window`). `HEAP`, `PALLOC` and `TT` were seen by a local one-hart kernel-only boot of this change (150, 625 and 46 takes on 237 entries) before the rows were written; the rest are from reading the code, as the epic's first list was not (so they are the first to prune in LA7). They go with OD326 (the drain under `OBJ0`) or the class's item. The take pre-dates the epic (IOMMU6, IOMMU7).
- **`device_worker`** (a path of its own, `census::path::DEVICE_WORKER`, the kernel thread `device_worker` of `kernel/src/deferred.rs`; ODV1, obj0-registry, OD337 (2)): the work the device-domain side leaves for nobody to wait for, run on a kernel thread of its own instead of on the tail of whichever call is current: the destructions a handle close or a teardown began (steps 2 to 4 of IOMMU-SPEC 6.3), the moves a hart's evacuation began, the revokes a close began and the charges of freed vectors (`iommu::device_unit`, in units: 4 domains, 64 moves, 16 revokes). It takes `AIA` (`aia::with_irq`: the vector table), `IOMMU` (the store and the registers) and the frame and ledger gates inside them, and **never `OBJ0`** (its `IrqCtx` has no objects; TERMINATED is raised through the object slots' view, one take of the object's own lock). It replaces the rows of `AIA` and `IOMMU` on `call_tail_drain` (exception 3, as `iodomain_create` and the other device calls: an IOMMU's command queue). The memory worker (`memory_worker`) has its `VMOSTORE` row since OMM4 (below); the teardown worker (`teardown_worker`, OLF3) has its path and thread and no rows yet.
- **The interrupt path since ODV2** (obj0-devices, OD325, OD326): the route table is read with no lock (`aia::act` over the identity words and the source words), a source's aim and unmask are under the source's own lock (`IRQSRC`, one per line, after `AIA`, before `OBJ`: a per-instance class, so the allow-list does not cover it), a vector's notice and acknowledgement are each one take of the interrupt object's own `OBJ`, and `interrupt_ack`, `interrupt_deliver_here` and the first wait run on `CallCx` over the registry's view. Nine rows are gone: `AIA` on `device_interrupt`, `INTERRUPT_ACK` and `OBJECT_WAIT`, `IOMMU` on `INTERRUPT_ACK` and `OBJECT_WAIT`, `OBJ0` on `device_interrupt`, `INTERRUPT_ACK`, `INTERRUPT_DELIVER_HERE` and `OBJECT_WAIT`. `IOMMU` on `INTERRUPT_DELIVER_HERE`, `HART_SET_ONLINE` and `DEBUG_STAT` are `exception 4` (owner answers 2 and 9: a synchronous placement and administrative reads; ODL3 removed the `DEBUG_STAT` row, its reads taking no lock since ODV4). **`route_work`** (a path of its own, `census::path::ROUTE_WORK`, exception 3): a route change's second half on the identity's own hart (`aia::route_work`): the one `AIA` take that `opened` or `retired` needs, with the source's lock inside it, taken from the file's set of identities to open or retire (no scan). It was counted on `device_interrupt` and is not that path's: an interrupt takes nothing of `AIA`. A wired source's acknowledgement does not move the source: it asks the device worker (`aia::request_source_move`), which moves it under `AIA` and the source's lock; a vector's placement is the worker's too (`kcore::iovec::RouteWords::next_request`).
- **The shared work every call can run, since ORG5** (obj0-registry, OD337 (2); amendments (g) and (j)): four census paths, entered with `census::enter_off` and left with `census::set_path_off` (no lock, take or behaviour changes; no preemption point is added). **Trap paths of (g)**: `fp_slow` (`census::path::FP_SLOW`: `fp::entry_save`'s and `return_to_user_with`'s `bkl::lock` branches, the save of another thread's state from the unit and the claim of the thread's own) and `return_tail` (the slow return, `activate_current_slow`, wherever it runs: at the end of every full-path call and fault, not only from `user::return_tail`; the quick way takes no lock and stays on the caller's path). **Shared work under (j)**: `thread_end` (`THREAD_END`: `lifecycle::leave`, with the teardown of its process: the end of a thread and of its process, not the work of the call the thread was in; a call's own prefix, `process_exit`'s and `process_kill`'s marks, stays on the call's path) and `object_cleanup` (`OBJECT_CLEANUP`: `wake::notify_cleaning`, which runs `notify_held` (`cleanup_dead`, the pager reap) and `cleanup_dead` under `bkl::ensure`, so `OBJ0`'s acquisition is on the path, and every arm of `bury`, which runs only inside them; the burial's `iommu::closed`, `iommu::vector_closed` and `aia::release` are its `IOMMU` and `AIA` takes). `notify_held`'s takes were on `call_tail_drain` before; they are on `object_cleanup` now. **The rows moved with the work**: `OBJ0` on `fp_slow` (`to go: OLF2`), `thread_end` (`to go: OLF3`) and `object_cleanup` (`to go: OLF4`: the last arm owner, the exception arm; ODV3, OMM1 and OLF3 take their arms' sections out before it); `AIA` and `IOMMU` on `object_cleanup` are **OD337's quarantine** (`exception 3, OD337`: the destroyer's step 1 of IOMMU-SPEC 6.3 for a device domain, a vector and a wired interrupt, run at once on the destroyer's path), kept for good, and they replace the 32 rows of those two classes on `CHANNEL_READ`, `HANDLE_CLOSE`, `HANDLE_DUPLICATE`, `JOB_KILL`, `OBJECT_GET_INFO`, `OBJECT_SIGNALS`, `PORT_CREATE`, `PORT_UNBIND`, `PORT_WAIT_MANY`, `PROCESS_EXIT`, `PROCESS_KILL`, `PROCESS_MAP`, `PROCESS_SELF`, `collector`, `page_fault_full` and `return_tail`. The four `OBJ0` rows of `THREAD_YIELD`, `THREAD_INTERRUPT`, `THREAD_RESUME` and `THREAD_SUSPEND` were removed with them; the three thread calls' are back, `to go: ORG4`, and `THREAD_YIELD`'s stays gone (the thread calls' bullet below says why). What is **not** moved is the call's own: a wait for the page its own copy needs, a walk's fence and the thread's own copy sync stay on the call's path (ORG4 and the memory epics). The suite's `incidental_work_has_its_own_paths` (with `census_noise()`) and the kernel test `census_paths_restore_the_tag` check it.
- **`VMOSTORE` on `IODOMAIN_GRANT_VECTOR`** was on the call's own path, not `call_tail_drain`'s, because the call ended in `settle_vectors`, which ran `drain_destructions`, `finish_destroy` and `e.mem` inside the call (`move_vector_here`'s `settle_moves` likewise). Since ODV1 the call queues that work for the device worker instead and the take is gone (a refused grant's identity and charge come back on the worker's path). The epic gate's run 47975120325 (smoke a, PR #910 at 17496747) found it, 6 takes in 177 entries, with `call_tail_drain` already in place. It pre-dates the epic (IOMMU6).
- **`UART` on `other_kernel_thread`** (the `thread-tables` epic's hand-started smoke, run 48346991268, job `kernel (smoke b)`, four harts: 1 take in 513 entries; the previous smoke b, run 48336487894, had none, and shows no `##PAUSE` line). **The site**: the kernel timing probe (`kernel/src/sched_tests.rs`, `realtime_thread_stays_responsive_under_load`) runs on a self-test kernel thread and prints `##PAUSE <test> hart <h> late <us> us` through `pause::report` (`kernel/src/pause.rs`, `console::Console`, so `with_uart`) when a pause of the host covered one of its windows; the failing run's serial output has exactly one such line (`##PAUSE realtime_thread_stays_responsive_under_load hart 0 late 12005 us`), the only kernel-thread print in it that the previous run lacks. A host stall on the CI runner, so it comes or not by the runner's load. **It pre-dates the epic**: `pause::report` and the probe are untouched by TTB1 (the epic's diff adds no print on a kernel thread's path), and a self-test's own kernel thread is the `OD328` class above. The row is `OD328`, not an exception 3 row (the UART is a hardware unit's lock, exception 3, on the paths that are the console's own).
- **The device-domain calls' memory session** (epic gate run 47978350237 on PR #910: `VMOSTORE` on `IODOMAIN_CREATE`, 6 takes in 128 entries; `HEAP` on `IODOMAIN_UNMAP`, 1 in 21). In `kernel/src/arch/riscv64/iommu.rs`, `Kenv::obj` and `Kenv::mem` open a memory session (`vmofam::Session::call`, which can take `STORE`; `HEAP` at the session's end), and `Kenv::irq` and `irq_iommu` take the lazy ledger (`kmem::lazy_jobs`; `HEAP` through `heap::at_jobs`, which takes none since LGS2: the rows stay for `MLK4`'s census). Rows for the calls whose code (`ksys/src/iodomain.rs`) uses those: `VMOSTORE` on `IODOMAIN_CREATE` (`e.obj`, `e.mem`); `HEAP` on `IODOMAIN_MAP` (`e.obj`, `e.mem`), `IODOMAIN_UNMAP` (`e.obj`; `e.mem` through `unmap_in`, `settle_pending`, `release`) and `IODOMAIN_GRANT_VECTOR` (`e.irq_iommu`, `e.irq`). Calls that use only `obj_iommu` (`iodomain_fault_read`) or only `e.irq` with no charge are not given rows on this reading. The takes pre-date the epic (IOMMU6, IOMMU7).
- **`AIA` on `IODOMAIN_CREATE`: the create's own failure** (ODV3 follow-up to PR #971). The normal path takes no `AIA` (`iodomain_create`'s loop and `create_in` in `ksys/src/iodomain.rs` take `IOMMU` through `e.iommu`, the objects' own `OBJ` over the call's view, and the caller's `HT` only for the new handle's insert, `IoEnv::create`, since the ODV3 follow-up). The create's own failure, a refusal after the domain was made (its object refused for the job's object limit, or its fence not done), is `destroy_now`: `finish_destroy` looks at the interrupt table with `e.irq_iommu` (`AIA` then `IOMMU`: `domain_gone`, `domain_leaked`) and `ended` with `e.irq` (`AIA`: `domain_released`), on the call's own path, as `iodomain_destroy`'s begin does (`IODOMAIN_DESTROY`, `AIA` `exception 4`). `iodomain_create` is an administrative call (owner answer 8), so the row is `exception 4`, not `to go`: ODV3 changes how the call reaches its objects, not the destruction's table steps, which stay under `AIA`. No test reached it until the suite's `iodomain_create_failure_after_the_domain_was_made` (a job with an object limit of 0 refuses the object after the domain was made), which reads the `IODOMAIN_CREATE` cells of `IOMMU` and `AIA` and fails if the `AIA` cell does not rise. The Sites table is unchanged (no code moved).
- **The IOMMU's lock split (ODV4, OD335; owner answer 3).** A device domain's records are under a lock of their own, `IODOM` (one per domain slot, after `KSTACK` and before `IOMMU`: a per-instance class, so the allow-list does not cover it and it is not in the Sites table), and `IOMMU` is the unit's: taken to submit commands, write the directory, allocate a soft-context id or a slot, for a fault record and by an administrative read (`kcore::iodomain::Io`, `kernel/src/arch/riscv64/iommu.rs`'s `LazyUnit`). A fence is waited for with **no lock** (`IoShared::fence_look`, `iommu::look`: `PUSHED`, then `cqh`), so the polls that were nearly all of `IOMMU`'s takes on `IODOMAIN_MAP`, `IODOMAIN_UNMAP` and `device_worker` are gone: `iodomain_map` and `iodomain_unmap` take it once each, to submit (the suite's `iommu_unit_lock_per_submission` reads the cells: at most one take per entry), a create twice, a destruction twice. **No row leaves or is added**: `IOMMU` on the `IODOMAIN_*` calls and on `device_interrupt` stays (exception 3: the unit's lock, to submit and for the fault queue), and so do `AIA` and `IOMMU` on `object_cleanup` (`exception 3, OD337`: the destroyer's step 1 takes the domain's `IODOM` and then `IOMMU` once); `IODOMAIN_FAULT_READ` now takes no `IOMMU` (one hold of the domain's `IODOM`), and its row stays as the ticket says. The Sites count of `IOMMU` went from 37 to 34 (`lock_census.py sites --list`: `Kenv::locked` and the store's per-look takes are gone; a store step reaches `IOMMU` through `LazyUnit::get`; the count is of `e.iommu` sections, most of which now take only a domain's `IODOM`).
- **`IOMMU` on `PROCESS_UNMAP`: row removed (ORG1 follow-up).** The take was `cleanup_dead`'s `bury` of a device domain at the tail of the call (`iommu::closed`, 6.3 step 1), booked to the call. Since ODV1 (OD330 (1), #961) the device work is off the call tails and since ORG5 (OD337) the tail's destructions run in `object_cleanup` (`wake.rs`, `destroyed`: `iommu::closed` and `vector_closed` are called there), whose `IOMMU` row is `exception 3, OD337`: the census books those takes to that path, not to the call that ran it, so `PROCESS_UNMAP` has no `IOMMU` take left to allow. A take of `IOMMU` on `PROCESS_UNMAP` is a defect again.
- **`THREAD_INTERRUPT`, `THREAD_RESUME` and `THREAD_SUSPEND` since TTB3** (OD351): the three calls are hot calls (`kernel/src/user/hot.rs`: `thread_suspend_hot`, `thread_resume_hot`, `thread_interrupt_hot`) and take no `OBJ0`; the full-path versions (`calls.rs`) remain for the fall-back and still take it, so their three rows are relabelled `to go: ORG5` and **not removed**: until ORG5 the slow return, the FP slow save and a killed thread's end still run on whatever call is current and a gate boot with a kill or a pending register write can show them. The Sites row of `OBJ0` fell from 323 to 312: `thread_interrupt`'s and the suspend and resume calls' sections, `quiet_sleep`'s `bkl::lock`, `apply_pending_regs`'s `any_state`, and the `with_state` of `take_interrupt`, `interrupted_now`, `suspended_now` and `suspend_blocks`. `THREAD` is the thread's own lock (`klock::Class::Thread`, instance the thread id): one per thread, so it is in the census's per-instance group. **Since ORG5 (OD337) the work that landed on these calls' paths has paths of its own (the next bullet), but the fall-backs' own takes are not that work, and the three rows came back, `to go: ORG4`** (the obj0-registry epic's hand-started smoke, run 48481987450, every boot with the census: `OBJ0` on `THREAD_RESUME` 1 to 2 takes in about 850 to 2,800 entries, `THREAD_SUSPEND` 2 to 3, `THREAD_INTERRUPT` 1 to 2 where the suite makes the call). **The sites** (found by a boot that printed the stack of each take): the full path a hot call takes when the trap handler's quiet path declines it (`lock_free_syscall`, `kernel/src/arch/riscv64/trap.rs`: the process's attention word moved since the thread's last return, which every suspend and resume of a thread of the same process does, or dirty FP state): `thread_suspend_call`, `thread_resume_call` and `thread_interrupt` in `kernel/src/user/calls.rs`, each one `locked_state`. ORG4 deletes them (its title: the hot calls' fall-backs without `OBJ0`). **`THREAD_YIELD` has no row**: its takes in the same runs (1 to 3 in 16,000 to 387,000 entries, `HT` taken as often) were `settle_handle_table` (`kernel/src/user/lifecycle.rs`) at the tail of the full path, which took `OBJ0` for another thread's unsettled handle-table growth; a call that makes no handle has none to settle, so `trap::syscall` no longer runs it for `thread_yield` or the three thread calls (`THREAD_YIELD` is not a take ORG4 has to remove).
- **The registry's calls since ORG4** (obj0-registry, OD326 (7)): 18 rows and the 51 `SYSCALL_n` rows of `OBJ0` are gone (`HANDLE_DUPLICATE`, `HANDLE_REPLACE`, `HANDLE_CLOSE`, `OBJECT_SIGNALS`, `TIMER_CREATE`, `TIMER_SET`, `TIMER_CANCEL`, `TIMER_TAKE`, `SOCKET_CREATE`, `SOCKET_SHUTDOWN`, `CHANNEL_CREATE`, `EVENT_CREATE`, `EVENT_SIGNAL`, `PORT_CREATE`, `PORT_BIND`, `PORT_UNBIND`, `PORT_REARM`, `MEMORY_PRESSURE_CREATE`, and the three thread calls' `to go: ORG4` rows): those calls run over a `CallCx` (`kernel/src/user/call.rs`: the registry shared, a section of the call's own, the caller's table by its header) with no `OBJ0`, and the fall-backs of the hot calls take none either. The copying calls (`CHANNEL_WRITE`, `CHANNEL_READ`, `CHANNEL_READ_TXID`, `CHANNEL_CALL`, `SOCKET_WRITE`, `SOCKET_READ`, `PORT_QUEUE`, `PORT_WAIT_MANY`, `DEBUG_WRITE`, `OBJECT_SET_NAME`) keep their row as `to go: OMM2` (their own wait for a page a pager has not supplied or a walk's fence holds), `VMO_CREATE` `to go: OMM3`, `OBJECT_GET_INFO` `to go: OLF1`, `OBJECT_WAIT` `to go: ODV2` (the first wait on a vector's placement, `iommu::first_wait`: that ticket's), `DEBUG_STAT` `to go: ODL1` (the handle check and the selectors that read atomics or the caller's own space take none: 164, 216 to 218, 300, 310 to 318, 320 to 334, 347 to 353, 366, 367), `FUTEX_WAKE` `to go: IPF3`; every other call that still has a section is relabelled with the epic that takes it out. The kernel's own handle table is an `HtCell` (the last instance of `HT`, kept for good through its own share): every writer takes its `HT` (the kernel's ends, the pager's, the exception's, the loader's), the two calls that make an exception room inside an address-space section, `thread_spawn` and `process_start`, hold it from their start (`TableLocks::with_kernel`: the class allows it beside two process tables, `klock::KERNEL_HT_INSTANCE`), the collector's root step reads it under `COLLECTOR` and its `HT` with no `OBJ0` (so the `collector` row is gone), and a kernel thread's wait on an end reads it with no lock. An unassigned call number is refused BAD_SYSCALL at the top of `trap::syscall`, before any context. The Sites row of `OBJ0` fell from 254 to 239, and in ODV2 to 237 (the fault-queue interrupt and a vector's notice reach the objects through a view, `with_objs` is gone).
- **`FRAME` since MLK1** (OD315 (1)): a frame record is changed by compare-and-swap and a frame operation is a stretch with interrupts off, so no call, fault, wake, switch or interrupt takes `FRAME`: the 68 rows of the calls and tails are gone, and the Sites row went from 41 to 6 (the lock's own `lock` and `try_lock` in `kmem.rs`, boot's `init` and `size_for`, and the audit's `kmem::audit_frames`). **What is kept**: `DEBUG_STAT` (exception 4: the frame ledger's audit, `debug_stat` 230, stops the other harts (`quiesce`) and takes `FRAME` once; the leak oracle (`kmem::free_frames_accounted`) takes none, its terms being under the slot lock and `HEAP`), `idle` (exception 2: the debug build's audit that the idle loop runs when every sixteenth teardown asks, `ledger::debug_audit_if_asked`, `thread.rs`; the gate's boots are debug builds, so the take is real), `collector` (removed by ODL3: the code cannot reach it), and `boot` and `other_kernel_thread` (OD328). A take of `FRAME` on any other path is a defect of MLK1.
- **`VMOSTORE` since MLK3** (OD315 (4), OD347): the families are in a table read under the epoch, a tag comes from the hart's cache (its refill takes `SLOTLIST`), a pin is an atomic count, and a section's end queues a family for the drain, the notices, the reclaim or the swap sweep by a lock-free push; the 60 rows of calls, faults and tails are gone, and the Sites row went from 22 to 7. **What is kept**: `memory_worker` (exception 2, since OMM4: the drain's and the notices' pops under `STORE`, which were on `call_tail_drain` until then), `reclaim_pass` (exception 2: `calls::reclaim_pass` and `swap_pass` of a thread that met memory pressure (`retry_after_reclaim`, a fault's retry, `swap_make_room`, the swap wait), a path of their own, `census::path::RECLAIM_PASS`, so that other VMOs' work is not charged to the call; its `OBJ0` takes went in OMM4), `idle` (exception 2: the idle loop's passes pop the queues; the `collector` row went with ODL3, its sweeps do not), `DEBUG_STAT` (exception 4: the audit and `each_family` are administrative), and `boot` and `other_kernel_thread` (OD328). Since OMM4 a teardown drains nothing on its own path (its VMOs' pages are the memory worker's). A take of `VMOSTORE` on any other path is a defect of MLK3.
- **`PALLOC` since MLK2** (OD315 (2), OD346): user pages, page-table frames, the I/O page tables' frames and a DMA VMO's frames (the frame database's order-0 path, `kmem::KernelLeaf`) go through the hart's frame cache, so the leaf's lock is taken only to refill or drain it, which is the refill column; the rows of the user-memory calls, faults and tails that took it per frame are gone; the rows that stayed `to go: MLK4` were the heap's takes, which went with MLK4 (the bullet below). **What is kept**: `IODOMAIN_CREATE` (exception 4: a domain's second-stage root is one `alloc_contiguous(4)`, `ksys/src/iodomain.rs`, a driver's DMA setup, owner answer 8), `DEBUG_STAT` (exception 4: `debug_stat` is administrative, OD330 (2)), `idle` (exception 2: the idle loop's passes, trims and debug audit; the `collector` row went with ODL3), and `boot` and `other_kernel_thread` (OD328). A LARGE VMO's 2 MiB block (`kmem::KernelLeaf::alloc_contiguous` of 512 frames, bracketed by `census::refill_begin` and `refill_end`) is a batch under exception 1 (SCHED-SMP-SPEC (k)), so `VMO_CREATE` keeps no row. A heap run above order 4 and the class-N floor's settings (`kmem::run_take`, `run_give`, `set_heap_drawn`) are the heap's (`MLK4`): the kernel allocations over 2 KiB that ran under `HEAP` on a path take `PALLOC` on the same path, so every call, fault and tail path with a `HEAP` row has a `PALLOC` row `to go: MLK4`, put back by the red smoke of run 48254978816 (MLK2 had removed them with the per-frame rows, and the heap's runs were not yet gone). MLK4 removed them with the `HEAP` rows (the heap's runs of orders 0 to 4 come from the hart's cache, and a run above order 4 is a batch of one in the refill column). While frames are tight (T255) the frames go straight to or from the leaf, the cache emptied first: the cache's refill at its smallest, a batch of one, so those takes are in the refill column (exception 1; `kmem::SharedFrames`, as the heap's runs and the slots' are), and not tight frames alone make a take on a call's own path (smoke run 48283487358 showed 36,866 takes on `SWAP_DONE` and 37,258 on `VMO_WRITE` in the swap tests, which run with frames tight, on paths whose `PALLOC` rows MLK4 had removed). A hart that halts for a long idle gives its frame cache back only while frames are tight, as it does its runs and slots (it gave it back every time, so a child thread running on a sleeping hart took `PALLOC` twice: smoke run 48283487358, `large_messages_and_spawns_take_pools_only_per_batch`, 332 to 397 takes over 500 threads).
- **`HEAP` on `device_interrupt` and `timer_interrupt`**: the trap's tail runs `heap::service` (`trap.rs`: `external_trap`, `ipi_trap`, the timer's kernel-code branch), which calls `heap::rebalance_headroom` (`kernel/src/heap.rs`) when the headroom wants it: it took `JOBS` once (`kmem::jobs`; the class is gone since LGS3, OD342) and `HEAP` twice (`at_jobs` inside it and `with_heaps`). Run 47968164690 saw it on `device_interrupt` (`JOBS` 1, `HEAP` 2); `timer_interrupt` is the same call. Since LGS2 (OD341) the rebalance takes neither (the account and the commit are the machine's atomics; only `PALLOC`, for the leaf's floor). The `HEAP` rows went with `MLK4`.
- **`HEAP`, `PALLOC`, `KSTACK` and `ENTROPY` since MLK4** (OD315 (5) to (7), OD349): every row of those classes that was `to go: MLK4` is gone but the ones kept. The heap's runs of orders 0 to 4 (2 KiB to 64 KiB) come from the hart's cache of runs (`kcore::runcache`, `heap::cached_run`; the cached run stays the heap's and paid, marked in its record), the promised builds' slab pool has magazines per hart (`percpu::promise_mags`, with `heap::promise_slack` growing the promised part's slack by the frames they can strand), and a free of an early-boot arena block is two atomics, so no call or fault path takes `HEAP` or `PALLOC` for a small or ordinary allocation. A cache's refill or drain, a run above order 4 and a promised build's run are batches under the refill column (exception 1: `heap::bracketed`, `kstack::SetSide`, `entropy::pool_key`). A kernel stack's slot comes from the hart's cache (`kcore::slotcache`), and the admission of stacks is atomics (`kcore::kslots::Admission`), so a thread's creation and reap take no `KSTACK`; the idle trim and `DEBUG_STAT` keep their takes. Entropy: the hart's own generator (`rngcore::hart`), rekeyed from the pool after 16 KiB of output, so `ENTROPY` is taken once per rekey. **What is kept**: `idle` (exception 2: the idle loop's trims and flushes; the `collector` rows went with ODL3), `DEBUG_STAT` (exception 4) on `HEAP` and `KSTACK`, `boot` and `other_kernel_thread` (OD328) on `HEAP` and `KSTACK` (ODL3 removed `ENTROPY`'s: it has no row) (and `PALLOC`'s `IODOMAIN_CREATE` and `DEBUG_STAT` from MLK2). **A page fault taken from supervisor mode keeps the interrupted code's path and counts no entry** (census G3, `trap::trap_path`).
- **The pagers and swap areas since OMM1** (obj0-memory, LA5 F1 to F5, F11, F12): a pager's state (its life, its waiters, its request channel's end object, its swap area) is in its object's body under that object's `OBJ` (amendment (e); a family's `VMO` under it, amendment (l)), the areas' table and the writes and reads in flight are atomics, and the waits sleep prepare-first with no lock. The `OBJ0` Sites row went from 221 to 206: `waits.rs` `pager_wait` (eight `any_state`) and `wake_pager_waiters` (one), `wake.rs` `reap_dead_peers_in`'s pager reap and `destroyed`'s pager arm (one each), `calls.rs` `swap_make_room`'s room area, `send_notices`, `swap_out_page`'s stage and `swap_step`'s flush (one each). A pager's death (AVR1, OD417; it was the memory worker's `PAGER_DEATHS` unit and a waiter's 10 ms tick) is the close's own act: the kernel end of the request channel is watched, the close that destroys the user end's last handle pushes the pager on `Shared`'s stack of dead pagers, and its payer reaps it at the end of `call::pay` with no lock held (the takes are `OBJ` and a family's `VMO`, none of a covered class), so no call that closed no pager's reader reaps one on its tail and no worker looks. No row is removed: the calls that reach a pager's state still resolve their handles in a section of `OBJ0` (OMM3), and `object_cleanup` keeps its row for the job exception channels' reap (`to go: OLF4`).
- **The walks' fences since OMM2** (obj0-memory, LA5 F7, F8, M23 to M25, P8): the walker of a fenced VMO is in the VMO's record (`Vmos::walker`, set in the hold that puts the fence up) and the threads asleep on the fence are an intrusive list of nodes on their own stacks in the VMO's family (`kcore::fence`, `klock::waitlist::WaitList<FenceSleeper>`), both under the family's `VMO` lock, where the hold's last section bumps the VMO's own end counter (`Vmo::ended`, NR2: a range call is a holder too, one holder a VMO; the global `WALKS_ENDED` is gone): a join looks, links and lends (`PI` after `VMO`) in one hold, the end collects in a later one, and the sleep is the prepare-first one with no lock. `UserState::walkers`, `UserState::fence_links` and `fence::reserve` are gone. **Nine of the ten copying calls' rows leave** (`CHANNEL_WRITE`, `CHANNEL_READ`, `CHANNEL_READ_TXID`, `CHANNEL_CALL`, `SOCKET_WRITE`, `SOCKET_READ`, `PORT_QUEUE`, `PORT_WAIT_MANY`, `DEBUG_WRITE`, `to go: OMM2`): their own wait for a page a pager has not supplied (OMM1) and for a walk's fence (`need_restart`, whose need slot and kill look take no section since MLK3 and ORG4) take no `OBJ0`. **`OBJECT_SET_NAME` is relabelled `to go: OLF1`, not removed**: the four-hart kernel-only boot of this change (census) still showed 128 takes in 597 entries, the call's own section for the name of a **process** (`process_table_call`, routed there by `trap.rs` `names_a_process`: "the name of a process keeps its section until OLF1"), not a wait of its copy. `enter@kernel/src/user/fence.rs` leaves the entry points (it is gone), and the `OBJ0` Sites row went from 206 to 200: `fence.rs` `wait` (a `with_state` in the sleep's predicate and an `any_state` after it), the call of `enter` (an entry point) and its `any_state`, and `ended`'s two `any_state` (the wake pass and `unregister`). The fault path's full trap still holds `OBJ0` around `fence::wait` (`page_fault_full`, OMM3), which lets it go for the wait (`bkl::released`).
- **The process record since OLF1** (obj0-lifecycle): `PROCESS_CREATE`, `PROCESS_START`, `PROCESS_SELF`, `PROCESS_CLONE_HANDLES`, `PROCESS_SUSPEND`, `PROCESS_RESUME`, `THREAD_SPAWN`, `OBJECT_GET_INFO` and `OBJECT_SET_NAME` of a process run with no `OBJ0` (`kernel/src/user/proccalls.rs`), so their rows are gone; `PROCESS_EXIT` and `PROCESS_KILL` keep theirs for the teardown (OLF3). The process table is read under an epoch pin; a record's changing part is under its own `PROC` and the table's writers under their shard's `PROCS` (both one instance per record or shard: not covered classes). The `OBJ0` Sites row fell from 146 to 136.
- **The slow return, the traps and the private futex calls since OLF2** (obj0-lifecycle): no trap from user mode takes `OBJ0`, nor does the slow return to user
  mode, `thread_read_state`, `thread_write_state` or a **private** futex call, so the rows of `return_tail`, `fp_trap`, `fp_slow`, `other_exception`, `page_fault_full`,
  `THREAD_READ_STATE` and `THREAD_WRITE_STATE` are gone. The register state is a field of the thread's record under its `THREAD` (its kernel bytes are charged with the thread, T388); a hart's claim
  bookkeeping is in its `PerHart`. The four futex rows are kept for a `SHARED` key alone (one section around each resolution of the key, `waits::resolving`: the lock is let go with the space's `AS` held, and no step of the call is under it: IPF3). A user
  thread's first run holds `OBJ0` still (`user_thread_main`, OLF3) and was counted on `return_tail`; it has a path of its own now, `first_run`
  (`census::path::FIRST_RUN`), with its row. A kernel-mode trap keeps its pair until ODL1. The `OBJ0` Sites row fell from 136 to 118.
- **A process's and a thread's end since OLF3** (obj0-lifecycle): a new thread's first run, a thread's last step (`leave`), `process_kill` and a
  process's teardown take no `OBJ0`, so the rows of `PROCESS_EXIT`, `PROCESS_KILL`, `THREAD_EXIT`, `first_run` and `thread_end` are gone. The
  teardown of a process that never ran is the teardown worker's (`teardown_worker`, no row), and `job_object_destroyed` takes none (`object_cleanup`
  keeps the exception arm's, OLF4). `OBJ0` on `timer_interrupt` is the test builds' timer probes alone (ODL1). The `OBJ0` Sites row fell from 118 to 101.
- **The end of obj0-lifecycle since OLF4** (P14, P25, P28, P34, P35): `thread_set_sched`, `job_set_sched`, `job_kill`, `job_create`, `job_set_limits`,
  `system_set_placement`, `hart_set_online`, `hart_info`, `system_suspend`, the two exception-channel calls and `exception_resume` run with no `OBJ0`, and so
  do the idle loop (`forget_hart` walks the process table under a pin) and the cleanup of an exception object and of an exception channel's end, so the last
  fourteen `to go: OLF4` rows are gone. `hart_set_online` holds `AIA` across its reservation, the routes' move and its commit (`exception 4`, as before).
  `object_call`'s section is gone. The `OBJ0` Sites row fell from 101 to 87. One row is new: `TT` on `DEBUG_STAT`, the insert and the
  reap of the kernel thread that the test kernels' `debug_stat` 380 makes pinned to a hart and ends (the suite's only way to name a hart in a
  creation; OD315 (8): `TT` is kept for the paths that insert or remove a thread's record).
- **The memory calls and the user page fault since OMM3** (obj0-memory, LA5 M01 to M22, M28 to M31, M37, M40 to M42, X2; pairs P1 to P5, P10, P13, P14): every memory
  call runs over the call's context (`kernel/src/user/call.rs` `CallCx`, `trap::mem_route`; `pager_create_vmo` and `job_set_nonpaged` through `free_of_obj0`) with **no
  `OBJ0`**: the caller's handles looked up with no lock (OD276), the other processes read from their headers (`user::Index`, `ksys::Procs`: the job, the presence, a
  walker's share of the space; a target's end is its cell's `ending()`), `HT` where a call inserts in the caller's table or charges a job one of its handles names (`vmo_create_child`, `pager_create`, `resource_swap`, a LARGE
  `vmo_create`'s begin, `swap_attach` from its check to its area; `pager_create_vmo` and a LARGE `vmo_create`'s finish make their objects as
  `ksys::iodomain::make_object` does, which takes it for the insert alone), the spaces in ascending order, then the memory session (`calls::call_section`); every section after a call's begin is memory-only (`calls::mem_section`).
  The page fault the quiet path refuses has a branch of its own in `trap_handler_inner` with no `bkl::lock` (as the system call's), and the quiet fault's copy sync
  runs with none (`cow_sync_fault`); the points of a fault's path are switch points (`thread::preempt_point`, X7). **25 rows are gone**: `VMO_READ`, `VMO_WRITE`,
  `VMO_COMMIT`, `VMO_DECOMMIT`, `VMO_SET_SIZE`, `VMO_CREATE_CHILD`, `VMO_CREATE`, `PROCESS_MAP`, `PROCESS_UNMAP`, `PROCESS_PROTECT`, `PROCESS_MAP_INFO`,
  `PROCESS_CLONE_REGION`, `PROCESS_SYNC_ICACHE`, `PAGER_CREATE`, `PAGER_CREATE_VMO`, `PAGER_SUPPLY`, `PAGER_FAIL`, `PAGER_QUERY_DIRTY`, `PAGER_WRITEBACK_BEGIN`,
  `PAGER_WRITEBACK_DONE`, `SWAP_ATTACH`, `SWAP_DONE`, `RESOURCE_SWAP`, `JOB_SET_NONPAGED`, `page_fault_quiet` (the reclaim and swap passes a refused call or fault runs
  are on `reclaim_pass`). **`page_fault_full` is relabelled `to go: OLF2`**: its one remaining take is `trap.rs` `raise_fault`'s exception delivery (M32). The
  entry points `range_section`, `large_section_asking` and `copy_section` leave the Sites table, and the `OBJ0` Sites row went from 200 to 158 (the memory calls'
  `locked_state` and `any_state` sections, `vmo_resolve`'s two, `page_fault_quiet`'s `bkl::in_trap`, `Between::Switch`'s `bkl::section`; the negative control
  `fault-omm3-resolve-locked`'s `bkl::section` in `map_plan` is counted, as ORG4's is).
- **The passes, the drain and the notices since OMM4** (obj0-memory, LA5 M33 to M36, M38, M39, M46 to M48, O2, P9; owner answer 1). The reclaim and swap
  passes run each part in a memory-only section (`calls::pass_section`: interrupts off, a local memory session, no `OBJ0`) and each visit in a `visit_section`
  (the owner's `AS` through the process table's index, PT2, then the family's); the drop of a run, which held `OBJ0` across up to 16 visits so that no switch
  point parked the thread with the VMO busy, is **a stretch with interrupts off and no lock** (`calls::reclaim_drop`; a debug kernel asserts that no switch
  point comes inside it, the hart's `no_switch`). The drain of the dying VMOs and the pagers' dirty notices left the call and fault tails: they are the memory
  worker's items (`deferred::DRAIN_WORK`, `NOTICE_WORK`), queued by the section's end that put a family on the drain or notice list, after the family's lock;
  a drain unit pops one family under one short hold of `VMOSTORE` and steps it with interrupts off, and a call refused for room while a drain is pending runs
  units itself (`vmofam::help_drain`, amendment (e) exception 2), on the census path `memory_worker`. `kcore::aspace::NOTICE_PENDING` and the thread's drain
  duty (`cowsync::Owed::owe_drain` and its three siblings) are deleted, and so is the path `call_tail_drain` with its census constant (its number,
  `SYSCALLS + 12`, is not reused). The frame ledger's reading takes its processes from the table's index with the other harts stopped (`ledger::read`), and
  `job_ledger` reads the root job's object from its published copy. **Rows**: `OBJ0 reclaim_pass`, `OBJ0 call_tail_drain` and `VMOSTORE call_tail_drain` are
  gone; `OBJ0 idle` is relabelled `to go: OLF4` (the passes take none; `hart_idle_step`'s `forget_hart` still does); `VMOSTORE memory_worker` is added
  (exception 2: the takes moved from `call_tail_drain`). The entry point `reclaim_section` leaves the Sites table, and the `OBJ0` Sites row went from 158 to
  146 (`reclaim_section` and its nine calls in `reclaim_step`, `swap_step` and `swap_out_page`, `reclaim_drop`'s `locked_state`, `ledger::read`'s and
  `job_ledger`'s `any_state`, less the entry point itself).
- **Shared futexes since IPF3** (ipc-fast, OD367): the SHARED key is resolved under the caller's `AS` lock and the VMO family's `VMO` lock alone, so the
  five rows `OBJ0` on `FUTEX_WAIT`, `FUTEX_WAKE`, `FUTEX_LOCK_PI`, `FUTEX_UNLOCK_PI` and `FUTEX_REQUEUE` (`to go: IPF3`) are gone; the section
  (`waits::resolving`) and `futex_wake_full`'s `locked_state` went with them, and the `OBJ0` Sites row fell from 85 to 83. A SHARED `futex_wait` and
  `futex_wake` also take the quiet path.
- The first list was made from the checkpoint smoke of `epic/lock-audit` (run 47959426214: eleven kernel jobs, twelve boots of the suite and the kernel-only
  tests at one, two and four harts) after LA1; its census artifacts, summed with `merge`, gave the pairs below.
- **The stall report takes no `OBJ0`** (obj0-lifecycle's epic gate, run 49050913462: `OBJ0` on `idle`, 4 takes, two reports of two sections each, in every job whose boot was silent for 30 s): `user::report_stall` and `user::report_processes` read the registry and the process table inside an epoch read section (`report_read`). No row changes; the `OBJ0` Sites row fell from 87 to 85.
- **No path takes `OBJ0` since ODL1** (obj0-delete): the last takers (boot's loader and `init_state`, the kernel threads' object calls, the kernel-mode trap, the
  reschedule's release and reacquire, `debug_stat`'s legacy selectors, the test builds' timer probes, the two fault controls that put a call back under it) are
  gone with the lock itself. The rows `OBJ0` on `DEBUG_STAT`, `boot`, `other_kernel_thread` and `timer_interrupt` are removed and the Sites row went from 83 to 0.
  ODL2 removed the class from `klock::Class` and the lock's file (the order checker is `kernel/src/lockcheck.rs`): the bullets above are the record of how the
  rows went, and `OBJ0` in them names a class that no longer exists.

- **The audit of ODL3** (obj0-delete, the last of the program): eleven rows that none of the five runs named here shows outside refills, and that the code cannot
  reach any more (MLK1 to MLK4, TTB1, ODV4; some were in the first list, from a run before those), are removed. The runs: the epic gates 48936303288 (obj0-memory), 49069244398 (obj0-lifecycle) and 49127563301 (ipc-fast), main's push run 49132408055 and this
  epic's smoke 49144755154 (red: some boots ended early, so it shows only what a row may be seen by). `VMOSTORE`, `FRAME`, `HEAP`, `PALLOC`, `KSTACK` on
  `collector`: the collector's thread takes none of these outside a heap or stack-cache refill (`STORE` is the memory worker's, the passes', the audits';
  `FRAMES` is `init`'s and the audit's; a run or a slab of the heap is a batch in the refill column). `TT` on `path_200` and `path_201`: the census tests'
  tagged threads sleep and yield and never insert or remove a record (TTB1 made the lookups lock-free). `IOMMU` on `DEBUG_STAT` and `IODOMAIN_FAULT_READ`:
  every selector reads the shared counters and `iodomain_fault_read` one `IODOM` (ODV4). `ENTROPY` on `boot` and `other_kernel_thread`: `entropy::init` runs
  before the census starts, and `pool_key`, the only other take, is in the refill column. **Kept though not shown**: `VMOSTORE`, `FRAME`, `HEAP` and `PALLOC` on
  `other_kernel_thread` (the auditor thread of `the_frame_ledger_is_exact_while_the_boot_loader_builds_a_program`, added after the last of those runs, reads
  the books under all of them), `UART` on `other_kernel_thread` (the pause report, when a host stall covers a probe's window: run 48346991268) and the creating
  calls' `SLOTGROW`, `SLOTLIST` and `COLLECTOR` rows (by design, OD328).
- **`COLLECTOR` on `DEBUG_STAT`** (overnight run 49468853952, job `allocation failure`: 109 takes, one for each run of the sweep's scenarios up to
  where it stopped): `debug_stat` 205 runs a whole reachability sweep (`collector::sweep_whole`, built with `fault-alloc` alone), which takes the
  collector's lock. The take is older than the list: only the fault-alloc kernel has it, and no run with the census had booted that kernel (`make os-allocfail`
  is an overnight target). `debug_stat` is administrative (exception 4, OD330 (2)). No code takes the lock anywhere new and the Sites row is unchanged.

## Allowed takes

| Class | Path | Allowed by |
|---|---|---|
| COLLECTOR | `CHANNEL_CREATE` | exception 2 |
| COLLECTOR | `CLOCK_CREATE` | exception 2 |
| COLLECTOR | `DEBUG_STAT` | exception 4 |
| COLLECTOR | `EVENT_CREATE` | exception 2 |
| COLLECTOR | `INTERRUPT_CREATE` | exception 2 |
| COLLECTOR | `PORT_CREATE` | exception 2 |
| COLLECTOR | `SOCKET_CREATE` | exception 2 |
| COLLECTOR | `TIMER_CREATE` | exception 2 |
| COLLECTOR | `collector` | exception 2 |
| AIA | `DEBUG_STAT` | exception 4 |
| AIA | `HART_SET_ONLINE` | exception 4 |
| AIA | `INTERRUPT_CREATE` | exception 4 |
| AIA | `INTERRUPT_DELIVER_HERE` | exception 4 |
| AIA | `IODOMAIN_CREATE` | exception 4 |
| AIA | `IODOMAIN_DESTROY` | exception 4 |
| AIA | `IODOMAIN_GRANT_VECTOR` | exception 4 |
| AIA | `boot` | OD328 |
| AIA | `device_worker` | exception 3 |
| AIA | `object_cleanup` | exception 3, OD337 |
| AIA | `route_work` | exception 3 |
| VMOSTORE | `DEBUG_STAT` | exception 4 |
| VMOSTORE | `boot` | OD328 |
| VMOSTORE | `idle` | exception 2 |
| VMOSTORE | `memory_worker` | exception 2 |
| VMOSTORE | `other_kernel_thread` | OD328 |
| VMOSTORE | `reclaim_pass` | exception 2 |
| TT | `DEBUG_STAT` | OD315 |
| TT | `PROCESS_START` | OD315 |
| TT | `THREAD_SPAWN` | OD315 |
| TT | `boot` | OD315 |
| TT | `other_kernel_thread` | OD315 |
| TT | `switch_reap` | OD315 |
| KSTACK | `DEBUG_STAT` | exception 4 |
| KSTACK | `boot` | OD328 |
| KSTACK | `idle` | exception 2 |
| KSTACK | `other_kernel_thread` | OD328 |
| IOMMU | `HART_SET_ONLINE` | exception 4 |
| IOMMU | `INTERRUPT_DELIVER_HERE` | exception 4 |
| IOMMU | `IODOMAIN_CREATE` | exception 3 |
| IOMMU | `IODOMAIN_DESTROY` | exception 3 |
| IOMMU | `IODOMAIN_GRANT_VECTOR` | exception 3 |
| IOMMU | `IODOMAIN_MAP` | exception 3 |
| IOMMU | `IODOMAIN_UNMAP` | exception 3 |
| IOMMU | `boot` | OD328 |
| IOMMU | `device_interrupt` | exception 3 |
| IOMMU | `device_worker` | exception 3 |
| IOMMU | `object_cleanup` | exception 3, OD337 |
| SLOTGROW | `CHANNEL_CREATE` | exception 1 |
| SLOTGROW | `EVENT_CREATE` | exception 1 |
| SLOTGROW | `EXCEPTION_RESUME` | exception 1 |
| SLOTGROW | `FILE_COPY` | exception 1 |
| SLOTGROW | `FILE_CREATE` | exception 1 |
| SLOTGROW | `INTERRUPT_CREATE` | exception 1 |
| SLOTGROW | `IODOMAIN_CREATE` | exception 1 |
| SLOTGROW | `IODOMAIN_GRANT_VECTOR` | exception 1 |
| SLOTGROW | `JOB_CREATE` | exception 1 |
| SLOTGROW | `JOB_EXCEPTION_CHANNEL` | exception 1 |
| SLOTGROW | `MEMORY_PRESSURE_CREATE` | exception 1 |
| SLOTGROW | `object_cleanup` | exception 1 |
| SLOTGROW | `other_exception` | exception 1 |
| SLOTGROW | `PAGER_CREATE` | exception 1 |
| SLOTGROW | `PAGER_CREATE_VMO` | exception 1 |
| SLOTGROW | `page_fault_full` | exception 1 |
| SLOTGROW | `PORT_CREATE` | exception 1 |
| SLOTGROW | `PROCESS_CLONE_REGION` | exception 1 |
| SLOTGROW | `PROCESS_CREATE` | exception 1 |
| SLOTGROW | `PROCESS_EXCEPTION_CHANNEL` | exception 1 |
| SLOTGROW | `PROCESS_SELF` | exception 1 |
| SLOTGROW | `PROCESS_START` | exception 1 |
| SLOTGROW | `RESOURCE_DTB` | exception 1 |
| SLOTGROW | `RESOURCE_SWAP` | exception 1 |
| SLOTGROW | `SOCKET_CREATE` | exception 1 |
| SLOTGROW | `STREAM_CREATE` | exception 1 |
| SLOTGROW | `THREAD_SELF` | exception 1 |
| SLOTGROW | `THREAD_SPAWN` | exception 1 |
| SLOTGROW | `TIMER_CREATE` | exception 1 |
| SLOTGROW | `VMO_CREATE` | exception 1 |
| SLOTGROW | `VMO_CREATE_CHILD` | exception 1 |
| SLOTGROW | `VMO_CREATE_DMA_IN` | exception 1 |
| SLOTGROW | `VMO_CREATE_MAKER` | exception 1 |
| SLOTGROW | `VMO_CREATE_PHYSICAL` | exception 1 |
| SLOTGROW | `VMO_READ_ASYNC` | exception 1 |
| SLOTGROW | `boot` | exception 1 |
| FRAME | `DEBUG_STAT` | exception 4 |
| FRAME | `boot` | OD328 |
| FRAME | `idle` | exception 2 |
| FRAME | `other_kernel_thread` | OD328 |
| HEAP | `DEBUG_STAT` | exception 4 |
| HEAP | `boot` | OD328 |
| HEAP | `idle` | exception 2 |
| HEAP | `other_kernel_thread` | OD328 |
| PALLOC | `DEBUG_STAT` | exception 4 |
| PALLOC | `IODOMAIN_CREATE` | exception 4 |
| PALLOC | `boot` | OD328 |
| PALLOC | `idle` | exception 2 |
| PALLOC | `other_kernel_thread` | OD328 |
| UART | `DEBUG_STAT` | exception 3 |
| UART | `DEBUG_WRITE` | exception 3 |
| UART | `boot` | exception 3 |
| UART | `device_interrupt` | exception 3 |
| UART | `idle` | exception 3 |
| UART | `other_kernel_thread` | OD328 |
| SLOTLIST | `CHANNEL_CREATE` | exception 1 |
| SLOTLIST | `EVENT_CREATE` | exception 1 |
| SLOTLIST | `EXCEPTION_RESUME` | exception 1 |
| SLOTLIST | `FILE_COPY` | exception 1 |
| SLOTLIST | `FILE_CREATE` | exception 1 |
| SLOTLIST | `INTERRUPT_CREATE` | exception 1 |
| SLOTLIST | `IODOMAIN_CREATE` | exception 1 |
| SLOTLIST | `IODOMAIN_GRANT_VECTOR` | exception 1 |
| SLOTLIST | `JOB_CREATE` | exception 1 |
| SLOTLIST | `JOB_EXCEPTION_CHANNEL` | exception 1 |
| SLOTLIST | `MEMORY_PRESSURE_CREATE` | exception 1 |
| SLOTLIST | `object_cleanup` | exception 1 |
| SLOTLIST | `other_exception` | exception 1 |
| SLOTLIST | `PAGER_CREATE` | exception 1 |
| SLOTLIST | `PAGER_CREATE_VMO` | exception 1 |
| SLOTLIST | `page_fault_full` | exception 1 |
| SLOTLIST | `PORT_CREATE` | exception 1 |
| SLOTLIST | `PROCESS_CLONE_REGION` | exception 1 |
| SLOTLIST | `PROCESS_CREATE` | exception 1 |
| SLOTLIST | `PROCESS_EXCEPTION_CHANNEL` | exception 1 |
| SLOTLIST | `PROCESS_SELF` | exception 1 |
| SLOTLIST | `PROCESS_START` | exception 1 |
| SLOTLIST | `RESOURCE_DTB` | exception 1 |
| SLOTLIST | `RESOURCE_SWAP` | exception 1 |
| SLOTLIST | `SOCKET_CREATE` | exception 1 |
| SLOTLIST | `STREAM_CREATE` | exception 1 |
| SLOTLIST | `THREAD_SELF` | exception 1 |
| SLOTLIST | `THREAD_SPAWN` | exception 1 |
| SLOTLIST | `TIMER_CREATE` | exception 1 |
| SLOTLIST | `VMO_CREATE` | exception 1 |
| SLOTLIST | `VMO_CREATE_CHILD` | exception 1 |
| SLOTLIST | `VMO_CREATE_DMA_IN` | exception 1 |
| SLOTLIST | `VMO_CREATE_MAKER` | exception 1 |
| SLOTLIST | `VMO_CREATE_PHYSICAL` | exception 1 |
| SLOTLIST | `VMO_READ_ASYNC` | exception 1 |
| SLOTLIST | `boot` | exception 1 |

## Take sites

| Class | Entry points | Sites |
|---|---|---|
| COLLECTOR | `COLLECTOR.lock@kernel/src/user/collector.rs` | 6 |
| AIA | `TABLE_LOCK.lock@riscv64/aia.rs`, `with_table@riscv64/aia.rs`, `aia::with_irq`, `with_irq@riscv64/aia.rs` | 15 |
| VMOSTORE | `STORE.lock@kernel/src/vmofam.rs`, `STORE.try_lock@kernel/src/vmofam.rs`, `vmofam::audit`, `vmofam::each_family`, `audit@kernel/src/vmofam.rs`, `each_family@kernel/src/vmofam.rs` | 7 |
| TT | `shard.lock.lock()`, `table.insert@kernel/src/thread.rs`, `tab().insert`, `table.remove_with@kernel/src/thread.rs`, `tab().for_each_locked` | 12 |
| KSTACK | `SLOTS.lock@kernel/src/kstack.rs`, `slots@kernel/src/kstack.rs`, `KPT.lock`, `KASPACE.lock` | 23 |
| IOMMU | `STATE.lock@riscv64/iommu.rs`, `STATE.try_lock@riscv64/iommu.rs`, `locked@riscv64/iommu.rs`, `self.get@riscv64/iommu.rs`, `.obj_iommu@ksys/src/iodomain.rs`, `.frame@ksys/src/iodomain.rs`, `.iommu@ksys/src/iodomain.rs` | 34 |
| SLOTGROW | `self.grow.lock@klock/src/slotpool.rs` | 1 |
| FRAME | `FRAMES.lock@kernel/src/kmem.rs`, `FRAMES.try_lock@kernel/src/kmem.rs`, `FrameHeld::take_counted`, `kmem::audit_frames` | 6 |
| HEAP | `HEAPS.lock@kernel/src/heap.rs`, `with_heaps@kernel/src/heap.rs`, `heap::locked`, `locked@kernel/src/heap.rs` | 17 |
| PALLOC | `PALLOC.lock@kernel/src/kmem.rs`, `with_leaf@kernel/src/kmem.rs` | 17 |
| ENTROPY | `POOL.lock@kernel/src/entropy.rs` | 2 |
| UART | `with_uart@kernel/src/console.rs` | 4 |
| SLOTLIST | `self.list.lock@klock/src/slotpool.rs` | 9 |
