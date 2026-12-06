---
id: MLK4
kind: slice
title: "mem-locks 4: per-hart caches for kernel runs up to 64 KiB and for kernel-stack slots; an entropy generator per hart"
area: kernel
horizon: long
complexity: M
change_risk: M
epic: mem-locks
blocked_by: [MLK3]
refs: [MLK0, OD315, OD293, OD294, HD1, KERNEL-V1-SPEC, docs/prompts/sync-scale.md]
---

**What.** OD315 (5) to (7).

1. **Kernel runs.** Allocations over 2 KiB and up to 64 KiB (orders 0 to 4) come from per-hart caches of runs per order.
   - Today `large_alloc` and `large_free` (`kernel/src/heap.rs` about lines 606-662) take `HEAP` and `PALLOC` every time.
   - `HEAP` and `PALLOC` are taken only to refill or drain a cache, and caches give runs back under tight frames (T255).
   - Runs are zeroed as handed out (OD226).
   - The charge to the commit is as today.
2. **Kernel-stack slots.** A per-hart cache of free slots.
   - Today `thread_spawn` takes `KSTACK` 0 twice (`kernel/src/kstack.rs` about lines 456 and 481).
   - `KSTACK` 0 is taken only on refill and drain; the kernel page table's lock only when a slot is mapped anew.
   - The window's sizing (OD293, OD294) is unchanged.
3. **Entropy.** Each hart has its own generator, keyed from the pool and rekeyed after a bounded output (the engineer states the
   bound with its reason, as Linux's per-CPU CRNG does). `ENTROPY` is taken only to rekey. HD1 holds.

**Acceptance, written first.**
- Host models of the run cache and the slot cache: no double hand-out, drains under tight mode.
- A host test that a per-hart generator rekeys at its bound and that two harts' streams differ.
- Suite `large_messages_and_spawns_take_pools_only_per_batch`: 1,000 64 KiB `channel_write` and `channel_read` pairs and 500
  `thread_spawn` and exit pairs on two harts take `HEAP`, `PALLOC` and `KSTACK` 0 at most once per batch. Process creation takes
  `ENTROPY` at most once per rekey.

**Review.** **Fable**, in this PR. **PR.** One PR into `epic/mem-locks`.
