---
id: Q-KTABLE
kind: decision
title: The kernel's own handle table: its writers cannot take HT 0 under an address space (ORG4 section 4)
area: kernel
horizon: long
---

ORG4 section 4 says the kernel's table is an `HtCell` whose inserts, removes and replaces take `HT` (instance 0), so that the collector's roots, a kernel
thread's wait and the pager's request writes need no `OBJ0`. Building it found that several writers run inside an address-space section (`ksys/src/exception.rs`,
`pager.rs`, `job.rs`, `thread.rs`, `kernel/src/user/loader.rs`, `lifecycle.rs`), where `HT` cannot be taken (the order is `HT` before `AS`). ORG4 therefore built the cell
(instance `u32::MAX`, the last of the class, kept for good in `user::ktable()`, read with no lock by `KernelEnd::wait_readable`), but its writers still run in a section of
`OBJ0` through `HtCell::owned_table`, and `collector::kernel_step` reads it under `OBJ0` too (row `OBJ0 | collector | to go: ODL1`).

What the owner decides: (a) the writers move out of the address-space sections (the table's change is done after the section, from a note it leaves), or (b) the table
gets a lock of its own that comes after `AS` (a new class, which `INVARIANTS.md` K5 must list), or (c) the kernel table stays under `OBJ0` until ODL1 deletes the lock.
Until then the kernel table's writers and the collector's root step take `OBJ0`.
