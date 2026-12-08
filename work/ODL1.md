---
id: ODL1
kind: slice
title: "obj0-delete 1: the sites the area epics leave: boot, diagnostics and the self-tests (LA3 group G), the kernel-mode trap's pair, reschedule's re-take, the timer probes, debug_stat's selectors"
area: kernel
horizon: long
complexity: M
change_risk: H
epic: obj0-delete
blocked_by: [IPF0]
refs: [ODL0, ORG0, ORG4, OLF0, OLF2, OLF3, MLK4, LA3, LA6, OD326, OD330, OD337, docs/records/notes/2026-12-08-obj0-inventory-registry.md, docs/records/notes/2026-12-08-obj0-inventory-lifecycle.md]
---

**What.** Every take of `OBJ0` that the area epics leave, by their umbrellas' lists. Start by regenerating the list:
`python3 scripts/lock_census.py sites --list` filtered to `OBJ0`, against the allow-list's remaining `OBJ0` rows. **If the list holds a site that
no item below names, stop and file a `kind: decision` item: an area epic left a take its umbrella did not list, and the plan, not this ticket,
decides its home.**

**The design: no new lock.** Each site below reads or writes state that an area epic already moved under its own lock, an epoch or an atomic.
The site uses that accessor; nothing is invented here.
- **Boot (LA3 G1, `init_state`; the `boot` rows).** The registry, the tables and the kernel's own handle table (`HtCell` 0, ORG4) are built by the
  boot hart before any other hart is started. The other harts start through the SBI's `hart_start`, which orders the boot hart's writes before
  them, so the build needs no lock. The writes use the structures' own constructors (no `&'static mut`). The `boot` path's `OBJ0` row goes.
- **The diagnostics (G2 to G12, `kernel/src/user/mod.rs`).** `backstops`, `reported`, `job_ledger`, `process_count`, `sweep_epoch`,
  `report_processes`, `report_stall`, `try_process_name`, `pager_leftovers`, `live_objects`: each reads atomics (the counts, ORG4's two
  reported atomics, OLF1's backstop counters) or walks a table under the epoch (the process index, OLF1; the registry's slots, ORG2), one
  record at a time, under that record's own lock where it reads more than one field. A diagnostic may see a torn total across records; each
  record is self-consistent. `try_process_name` loses its `bkl::try_lock` (an epoch lookup by pid cannot block). G12 `with_objs` is
  `user::objs()` with no section (ORG4).
- **The kernel-mode trap's `bkl::lock` pair** (`arch/riscv64/trap.rs:trap_handler_inner`, the final `else`, `:678-697`; LA6 F4, OLF2 2). What
  reaches it from kernel mode, by reading `trap_body` (`:836`) and its kernel branch (`:855-900`):
  - **A kernel page fault** (cause 12, 13, 15 from S-mode): the self-tests' lazy kernel regions (`selftest.rs:485` `lazy_commit_on_read`, `:506`
    `lazy_commit_on_write`) and the expected faults of the probes (`expected_here()`). Its handler is kept as it is: a stale entry is flushed and
    retried with no lock; otherwise it takes `Session::kernel_as` (`vmofam.rs:500`): `KASPACE` (class `KSTACK`, instance 2, `kmem.rs:539`), then the
    memory leaves the fault needs (frames from the hart's cache, `PALLOC` and `HEAP` only in a refill, MLK1/MLK2/MLK4). **Why the interrupted code
    cannot hold one of them:** every class the handler takes is at or after `VMO` in the order, and the handler already refuses, with a fatal report, a
    fault taken while the hart holds any lock of class `VMO` or later (`trap.rs:866`, `bkl::violates(Class::Vmo)`; this check moves to
    `klock::held::violates` here, since ODL2 deletes `bkl.rs`). A lock before `VMO` held by the interrupted code (an `OBJ`, an `HT`) is below what
    the handler takes, which the order allows. It runs with interrupts off and reaches no switch point. Its census path is the interrupted code's
    (MLK4 item 4). So the pair goes and nothing replaces it; the self-tests that fault touch their lazy regions with no lock held (checked: the two
    above take none), and a self-test that faulted under a memory lock would be a kernel bug the fatal report names.
  - **Any other kernel-mode exception** (an illegal instruction, a misaligned access, a breakpoint in the kernel): a kernel bug. It prints and panics
    through the panic console, which takes no lock.
  No lock is taken by the trap itself; `trap_body`'s kernel branch is called with nothing taken around it.
- **`reschedule`'s re-take (LA6 G2).** With no caller holding `OBJ0` (ODL1 runs after every area epic), `bkl::release_all` and `reacquire`
  around the switch have nothing to release: delete both, and the debug check that no lock is held across a switch (`klock`'s held-lock
  checker) is the guard.
- **The timer probes (LA6 E4, LA3 F4 to F9, `probe::*`, test builds)** and the smp test's `do_work` (LA6 G4): use the kernel table (ORG4) and
  the per-hart timer queue's `TIMERQ`, as the code they probe does.
- **The self-tests** (`smp_tests.rs` 14, `user_tests.rs` 6, `selftest.rs` 5, `sched_tests.rs` 1 expressions of `locked_state`, `with_state`
  or `any_state`): each uses the accessor of the state it checks. A self-test that checked a property of `OBJ0` itself is deleted.
- **`debug_stat`'s selectors that read other areas' state** (ORG0's kept `DEBUG_STAT` row): each selector reads the area's atomics or walks
  under the epoch, as the diagnostics above. `debug_stat` stays administrative (OD330 (2)), but it takes no `OBJ0`.
- **The `other_kernel_thread` rows** (the self-tests' threads): go with the self-tests.

**Allow-list.** Every remaining `OBJ0` row goes: `boot`, `other_kernel_thread`, `DEBUG_STAT` (ORG4's relabel), `timer_interrupt` (OLF3's relabel:
the timer probes, E4). No other `OBJ0` row is left by the area epics (each named its rows' removing tickets); `idle` went in OLF4. The Sites count for `OBJ0` reaches 0 except `bkl.rs`'s own definitions, which ODL2 deletes.

**Acceptance, written first.**
- The kernel test `census_boot_takes_no_global_lock`: `debug_stat` 351 to 353 read the `boot` path's `OBJ0` cell after boot: 0. Fails today.
- Suite `diagnostics_take_no_global_lock`: each `debug_stat` selector and `object_get_info` topic called 1,000 times on two harts: zero `OBJ0`.
- The epic gate's census shows no `OBJ0` cell on any path.

**Review.** **Fable**, in this PR. **Smoke checkpoint** after it merges. **PR.** One PR into `epic/obj0-delete`.

(blocks: ODL2)
