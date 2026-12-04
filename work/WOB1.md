---
id: WOB1
kind: slice
title: "wake-observers 1: kcore observer lists, stored signal words and the transaction-id map, with models and loom first"
area: ipc
horizon: long
complexity: H
change_risk: H
epic: wake-observers
blocked_by: [KSC0]
refs: [WOB0, OD277, W-SPEC, PK1, PQ1, C3b, docs/prompts/sync-scale.md]
---

**What.** The pure half of W-SPEC's amendment of 2026-12-04, items 1, 2 and 5. Nothing in the kernel calls it yet.
- **Observers per object.** Each registry object holds a list of observers:
  - a thread waiter (mask, the handle it waits through, as a table slot and generation, and its thread id);
  - a `channel_call` waiter (transaction id, kept in a per-end map from transaction id to waiter);
  - a port binding.
- **Room is prepaid.** An observer's room is paid for when it registers (the thread's wait record, or the binding's charge), so
  notifying never allocates (KT9).
- **Signals are stored.** Each object's signal word is stored and updated by every mutating `kcore::ipc` operation. A pair's peer
  word is updated in the same step.
- **Notify.** A mutation returns, as a value, the thread ids to wake and the ports whose ready lists changed. A binding is listed
  on its port's ready list in first-come order (PQ1).
- **Port waiters.** Today's wake-one baton is kept for now: the LIFO order and the limit are `ipc-fast`'s.
- **Handle removal** returns only the observers registered through that handle. A destroyed object returns all of them.
- **Lookups.** `channel_has_txid`'s queue scan is replaced by the map; `read_txid`'s `pick` uses it too.

**Acceptance, written first.**
- `kcore/tests/observer_model.rs`: random sequences of create, write, read, call, reply, close, replace, transfer, bind, unbind,
  rearm, destroy and kill.
  - **Reference:** today's `WaitTable` plus dirty log, kept as test code. The set of threads that end up runnable and the ports'
    ready lists must equal the reference's after every step.
  - **Exception:** where the reference wakes spuriously (overflow, or a forced touch of another handle), the new set may be
    smaller, and every thread the reference wakes but the new code does not must have a false predicate. Check it.
- `kcore/tests/observer_concurrency.rs` (loom and shuttle): register against mutate against close, no lost wake (PK1 per object).
  Negative controls: register after the check without preparing; notify outside the mutation's section.
- Mutation checks: a mutation that forgets a peer's word; a close that wakes nobody.
- Notify allocates nothing: the counting-allocator test, as the `*_noalloc` tests.

**Review.** **Fable** (wake path), in this PR. **PR.** One PR into `epic/wake-observers`.
