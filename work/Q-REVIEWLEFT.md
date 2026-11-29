---
id: Q-REVIEWLEFT
kind: decision
title: Old review findings that only the owner can settle (error order, accounts, overcommit, a quota status, timed-out requests)
area: kernel
horizon: long
epic: stability
refs: [T150, review-dispositions-2026-11-18, OD55, OD135, OD161]
---

**Where they come from.** T150 (2026-11-28) checked every review finding with no recorded outcome against the code. The ones below
are still true and are neither a crash, a hang, a race nor a leak: each is a choice of semantics or policy, which an agent may not
make. The evidence is in `docs/records/review-dispositions-2026-11-18.md`, section "T150: the findings checked against the code".

1. **`thread_spawn` reports NO_MEMORY before its argument and handle errors** (thread-spawn review finding 7). SYSCALLS.md gives
   "Errors, in order" with NO_MEMORY last, but the kernel checks the thread-id headroom (`kernel/src/user/calls.rs`,
   `thread_spawn`, `user_thread_ids_left`) and reserves the kernel stack (`prepare_user_thread`, in `thread_spawn_steps`) before
   `ksys::thread_spawn` looks at the record or the handle. That is deliberate KT9 structure: the stack is made first, so a refusal
   changes nothing. When two errors apply under exhaustion, the caller sees NO_MEMORY, not the earlier error. Options:
   (a) amend SYSCALLS to say that NO_MEMORY for the kernel stack and the thread ids may come first;
   (b) move the two checks after the record and handle checks, at the cost of a second critical section or an undo path.
2. **`max_prio` 0** (task 8 review finding 5). A job whose maximum is 0 runs its threads at priority 1 (`ksys/src/thread.rs`
   `clamp_prio`, SYSCALLS `job_set_sched`), and INVARIANTS PR1 now states that floor. SCHED-SMP-SPEC 4.9's PR1 has no floor.
   Options: (a) a spec amendment that adds the floor; (b) refuse `max_prio` 0 with INVALID_ARGS, which is an ABI change.
3. **memfsd fairness** (security review suspicion 9). Every connection is in memfsd's root account (`init/src/bin/memfsd.rs`,
   `POOL`: 200 connections and 2 MiB held for the whole server). The `Account` op exists (slice R step 2, b323bce5), but neither the
   session nor the launcher opens an account per program. So two programs can still take all 200 connections between them, by
   CLONE. Should the launcher (or the session) open a memfsd account for each program, and with what limits?
4. **Frame overcommit** (security review suspicion 10). Job limits are caps, not reservations, and some memory has no limit: the
   root-job services, memfsd's client file data in its own job, kernel object memory not fully charged (T1), and programs started
   by init's service launcher (`init/src/bin/launcher.rs`, no job role). So the machine's frames can run out. A lazy first touch
   that then finds no frame ends the toucher (SYSCALLS `process_map`, "a fault that ends the process"). OD135 says there is no
   out-of-memory killer and that an exhausted machine gives NO_MEMORY. Options: (a) accept overcommit, and record that a
   lazy-touch fault with no frame is the one place that kills; (b) make limits reservations against RAM (commit accounting);
   (c) require eager commit for the services. T263 (2) holds only the page-table part.
5. **A QUOTA status, and what a timed-out request did** (design review D16). OD135 and KERNEL-V1-SPEC 4.7 keep one NO_MEMORY for
   both a job limit and an exhausted machine. S9-SPEC open point 6 still recommends a separate QUOTA status as "its own small
   kernel slice", and no record answers it. The review also asked each protocol to say whether a request that timed out on the
   client side may still take effect at the server. No protocol spec (S4, R, SD) says so today. Two questions: is open point 6
   closed by OD135? And should each protocol spec state the effect of a timed-out request?
6. **The koid is a global creation counter** (security review suspicion 8, the remainder). `object_info` needs no right (OD55), and
   koids are allocated in order (`kcore/src/object.rs`). So two reads tell a process how many objects the whole system created in
   between: a low-grade activity channel. OD55 says the koid "reveals nothing a process cannot already see", which is slightly too
   strong. Is that acceptable (side channels out of scope), or should koids be drawn so as not to reveal a count?

**What it blocks.** Nothing in the stability epic. Each answer is a small change once given: a SYSCALLS line, a spec amendment, a
launcher change, or an OD.
