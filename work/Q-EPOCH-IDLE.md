---
id: Q-EPOCH-IDLE
kind: decision
title: Should a hart that halted with retired items in its epoch bag be woken to reclaim them
area: kernel
horizon: long
refs: [T192]
---

`thread::idle_main` reclaims its hart's epoch bag before it halts; when another hart's read section holds the epoch at that moment, it halts with
the items still in the bag, and they stay until something wakes the hart (`klock/src/epoch.rs`: "a hart that goes idle keeps its bag until its
next section"). The held memory is bounded (one bag per hart). Found on the obj0-lifecycle gate (run 49050913462):
`a_closed_pager_vmo_leaves_no_family_behind` counted a dead family's cell held that way by hart 0, halted with no timer. The test now wakes every
hart while it waits for the cells.

The question: is that enough, or should the kernel promise a prompt reclaim? Waking the halted hart needs a new step in the epoch protocol (the
reader that ends the blocking section, or an interrupt it takes after it, pokes the halted hart), with models; having the idle hart retry instead
of halting is polling (CONCURRENCY.md).
