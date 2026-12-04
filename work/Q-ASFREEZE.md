---
id: Q-ASFREEZE
kind: decision
title: Does T335 (no call locks every address space; the process backstop lifted) land before the freeze?
area: kernel
horizon: long
refs: [T335, FZ1, T70, T328, KERNEL-V1-SPEC, SCHED-SMP-SPEC]
---

**The question.** T335 removes the calls that lock every process's address space (`AsLocks::all`) and with them the 64-process ceiling
(`kcore::limits::AS_HELD_MOST`), replacing them with at most two `AS` locks, resolve-first for the calls that name a process, and walks over
the VMO's list of mappings one space at a time. It changes the kernel's lock model (`klock::Class::As`, SCHED-SMP-SPEC 3.3 by amendment) and
the copy-on-write sync. FZ1 declares the lock order and the backstops of v1 and is otherwise ready. Which comes first?

* **(a) T335 before FZ1 (recommended).** v1's own contract already asks for it: KERNEL-V1-SPEC 2.5 says RAM / 1 MiB processes, at most 2^20,
  and 4.3 says a VMO knows its mappings so that copy-on-write and decommit reach them; the take-all is the interim of the SCHED-SMP-SPEC
  amendment of 2026-11-22. Freezing it would declare a 64-process kernel and a lock rule ("up to 64 `AS` at once") that nobody wants kept, and
  KW1 holds for those calls only because of the cap. Cost: one epic of six slices (T335 section 5), three Fable reviews, before the last review.
* **(b) After FZ1.** The freeze records the 64 cap and the take-all as v1; T335 is the first change to the frozen lock model and reopens its
  review.

**Also, to confirm (no change proposed):** the target ceiling is the spec's RAM / 1 MiB, at most 2^20. Two other ceilings sit below it and T335
says so without changing them: the kernel-stack window (1 GiB of 32 KiB slots: at most 32768 user threads, so at most that many processes that
run) and the per-program job quota (T328, 256 processes).

**Where it sits.** With T70 (the object lock split, `epic/obj-split`, someday) in the set of epics that remove the kernel's stand-ins;
recommended order: T335 first (it needs nothing of T70, and T70 would otherwise carry the take-all through its own split).

FZ1 waits on this answer; once answered, FZ1 is blocked by T335 under (a), or this item is closed and T335 stays after FZ1 under (b).
