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
1a. **The per-call runs (census G1).** The `HEAP` takes the census shows about once per call on `vmo_read` (1.77), `vmo_write` (1.59),
    `channel_write` and `channel_call` (0.4) are runs: the transient buffers of `len` bytes, over 2 KiB and at most 64 KiB
    (`MAX_MSG_BYTES`), that `vmo_read_out` (`ksys/src/vmo.rs:610`), `copy_from_user_in_sec` (`kcore/src/usercopy.rs:281`) and
    `copy_in_chunked` (`kernel/src/user/trap.rs`) allocate and free, each `large_alloc` and `large_free` (`kernel/src/heap.rs:583`,
    `:658`) one take of `HEAP` and of `PALLOC`. Item 1's run caches cover them.
1b. **The promise pool.** `promise_alloc` and `promise_free` (`heap.rs:428`, `:446`) take `HEAP` per object outside the refill bracket
    (`promise_free` on every free of a promised index object, so on every decommit or close of a VMO that built one). The pool gets
    per-hart magazines of its own, refilled and drained a batch at a time under `HEAP` inside `census::refill_begin`/`refill_end`, as
    the ordinary magazines are; an object of the pool never goes to an ordinary magazine (as today).
2. **Kernel-stack slots.** A per-hart cache of free slots.
   - Today `thread_spawn` takes `KSTACK` 0 twice (`kernel/src/kstack.rs` about lines 456 and 481).
   - `KSTACK` 0 is taken on a call's path only on refill and drain; the kernel page table's lock (`KPT`) on a call's path only when a slot is mapped
     anew, inside a refill (the batch's slots are mapped under `census::refill_begin`/`refill_end`). **Off the calls' paths, two takes stay**
     (re-review major 3): the idle loop's `kstack::trim` (`kernel/src/thread.rs:637`, `kstack.rs:530-545`) takes the slot lock and `KPT` to unmap a
     batch of free slots past the mark (background work, exception 2: `KSTACK idle` kept), and `debug_stat`'s slot statistics (`free_slots`,
     `refused`, `trimmed` and the formula readers, `kstack.rs:674-762`) read `slots()` (administrative, exception 4: `KSTACK DEBUG_STAT` kept; not
     made atomic).
   - The window's sizing (OD293, OD294) is unchanged.
3. **Entropy.** Each hart has its own generator, keyed from the pool and rekeyed after a bounded output (the engineer states the
   bound with its reason, as Linux's per-CPU CRNG does). `ENTROPY` is taken only to rekey, inside `census::refill_begin`/`refill_end` (a rekey is a
   per-hart refill from the shared pool, exception 1). HD1 holds.
4. **`KSTACK` on `page_fault_full` (census G3) is not a slot.** It is `KASPACE` (`KSTACK` instance 2, `kernel/src/kmem.rs:539`), taken
   by `Session::kernel_as` (`kernel/src/vmofam.rs:500`, `take_tail` at `:534`) in the **kernel-mode** page-fault handler
   (`kernel/src/arch/riscv64/trap.rs:trap_body`, `:873`), which only the self-tests' lazy kernel regions and expected faults reach. The
   census tags it `page_fault_full` because the trap's path is chosen by cause, not by mode (`trap_path`, `trap.rs:498`, and the
   re-tag at `:680`). Fix: a page fault from supervisor mode (`sstatus.SPP = 1`) keeps the path of the code it interrupted
   (`trap_path` returns the current tag, and no entry is counted), so its takes land on `other_kernel_thread` or `boot`, which have
   `OD328` rows for every class it takes. The `KSTACK` row `page_fault_full` leaves the list in this PR; the other classes' rows on
   `page_fault_full` lose the kernel faults' share (the user faults' takes stay). `KASPACE` keeps its lock.
5. **The 21 stale `KSTACK` rows** of the allow-list (LA7 2.4: `CHANNEL_CALL` ... `timer_interrupt`, all `to go: MLK4`, written when the reap was charged to the resumed thread's path; the reap is on `switch_reap` since #913) are removed in this PR's first commit: the take is gone, not rare.

**Allow-list (review M7).** In this PR every row labelled `to go: MLK4` leaves, **except** the background and administrative ones: of the 67 `HEAP`
rows (LGS2 removed none: its account takes were counted by its own kernel counter, because the census cannot tell an account take from a run take on one
path) all leave but `HEAP idle`, `HEAP collector` (`exception 2`) and `HEAP DEBUG_STAT` (`exception 4`); of the 27 `KSTACK` rows (the 21 stale ones first,
item 5; `page_fault_full`, item 4; `switch_reap` and the rest, item 2) all leave but `KSTACK idle` (`exception 2`: the trim), `KSTACK collector`
(`exception 2`) and `KSTACK DEBUG_STAT` (`exception 4`: the slot statistics); the 3 `ENTROPY` rows all leave. `boot` and `other_kernel_thread` keep
`OD328`. **The background and administrative rows kept** (re-review major 3; the same rule in MLK1 to MLK4): the class's rows on `idle` and `collector` are
relabelled `exception 2` (background kernel threads: the idle loop's passes, trims and debug audit, the collector's sweep) and its `DEBUG_STAT` row
`exception 4` (`debug_stat` is administrative, OD330 (2); its statistics readers are not made atomic). Any of them the gate never shows is pruned by
ODL3, not here. A take of one of the three classes on any other path means this PR is not done.

**`PALLOC` rows (added by the fix of smoke run 48254978816).** MLK2 removed every per-frame `PALLOC` row, but the heap's runs over 2 KiB and the class-N floor's settings (`run_take`, `run_give`, `set_heap_drawn`) still take `PALLOC` on every path that has a `HEAP` row, so those call, fault and tail paths carry a `PALLOC` row labelled `to go: MLK4` (61 rows). They leave in this PR with the `HEAP` rows (`kernel/src/heap.rs` `large_alloc`/`large_free` through the run caches); the kept `PALLOC` rows are MLK0's list (`idle`, `collector`, `DEBUG_STAT`, `IODOMAIN_CREATE`, `boot`, `other_kernel_thread`). A take of `PALLOC` on any other path, tight frames included, means this PR is not done.

**Acceptance, written first.**
- Host models of the run cache and the slot cache: no double hand-out, drains under tight mode.
- A host test that a per-hart generator rekeys at its bound and that two harts' streams differ.
- Suite `large_messages_and_spawns_take_pools_only_per_batch`: 1,000 64 KiB `channel_write` and `channel_read` pairs and 500
  `thread_spawn` and exit pairs on two harts take `HEAP`, `PALLOC` and `KSTACK` 0 at most once per batch. Process creation takes
  `ENTROPY` at most once per rekey.
- Suite `entropy_per_hart_covers_process_map` (census G4): 1,000 `process_map` calls with no fixed address on two harts (the placement
  draw, `entropy::placement_below`, `kernel/src/user/calls.rs:312`) take `ENTROPY` at most once per rekey. The row `ENTROPY
  PROCESS_MAP` leaves the list.
- Suite `copies_take_heap_only_per_batch` (G1): 1,000 `vmo_read` and 1,000 `vmo_write` of 16 KiB on two harts take `HEAP` and `PALLOC`
  at most once per batch; 1,000 `vmo_decommit` of pages of a VMO with built promised leaves take `HEAP` only in refills.
- **The census is the check** for the three classes: the epic gate's census shows them outside the refill column only on `boot`,
  `other_kernel_thread`, `idle`, `collector` and `DEBUG_STAT` (`ENTROPY` on none of the last three).
- Kernel test `kernel_fault_keeps_its_path` (G3): a self-test's lazy kernel region faulted from a kernel thread adds no entry to
  `page_fault_full` and its `KSTACK` take is on `other_kernel_thread`. Negative control: the old `trap_path`.

**Review.** **Fable**, in this PR. **PR.** One PR into `epic/mem-locks`.
