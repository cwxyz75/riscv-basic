---
id: KLIM13
kind: slice
title: "The unlink stack's consumers take private batches (swap-all, process 16, push the rest back as one chain): no `consuming` flag"
area: kernel
horizon: long
complexity: H
change_risk: H
epic: kernel-limits
blocked_by: []
refs: [KLIM0, KLIM1, CONCURRENCY]
---

**Owner decision (2026-12-15): option A.** KLIM1's follow-up (PR #1123) added `Jobs::consuming`, a try-only busy bit that keeps a creator's
inline unlink (`unlink_inline`, 16 slots) and the collector's `unlink_pending` from consuming the unlink stack together. CONCURRENCY rule 5:
a hand-rolled busy bit is a lock. Remove it without adding a lock.

**The design.** Producers push dead slots on the lock-free stack, as today (`free_record`). A consumer **detaches the whole stack with one
atomic swap to empty** (Linux's `llist_del_all`: no ABA, since no node is popped singly), then owns that chain privately. It unlinks up to
its budget (16), taking each slot's parent lock in turn, and pushes the **remainder back as one pre-linked chain** (a single
compare-and-swap loop on the head, the chain's tail pointed at the current head). Two consumers therefore never hold the same slot, so
the collector and a creator may run at once. The `held` list (the shared leftover) and `consuming` both go. `unlinks_pending()` stays
a read of the head.

Points the engineer settles and states in the PR:
- Order: slots come back in any order; nothing relies on order (say how you checked).
- A consumer that is preempted or dies holding a private chain: the chain is owned by one thread that runs to the push-back; no step
  waits. State the bound on the time a slot is out of the stack (the budget, 16) and what `unlinks_pending()` reports meanwhile.
  `unlinks_pending()` must not read false while a consumer holds an unprocessed remainder that has not been pushed back; the
  creator's retry (KLIM1: a refusal runs `unlink_inline` and retries once) must still see the slots that matter. If it cannot, say how
  the refusal is reconciled (the consumer pushes the remainder back **before** it unlinks the first slot's parent, or processes in
  windows of 16 and pushes back the rest at once, so the out-of-stack interval is one slot's unlink).
- The transient QUOTA of SYSCALLS.md (KLIM1: "a creator that finds the collector mid-unlink still sees the refusal") should shrink to
  the one slot's unlink; update the text to what is true.
- Read `docs/reference/CONCURRENCY.md` first; no lock, flag or busy bit is added. Update INVARIANTS (J12/J13), TEST-TOOLS.md and the
  audit rows.

**Acceptance check (written first).** Host, `kcore/tests/`: two consumers racing over a stack of 1,000 dead slots under loom or
shuttle: every slot is unlinked exactly once, none retained, none lost, and the remainder push-back keeps the stack consistent; a
control `fault-unlink-shared-consume` (two consumers given the same chain, or the swap replaced by a read) fails on the exactly-once
invariant. The existing KLIM1 tests (`a_create_right_after_a_nested_close_is_not_refused_for_the_unlinks_lag`, slot reuse only after
unlink) pass unchanged or are tightened.

**Review and gates.** Fable (concurrency). Lock census: yes (one `make os-ktest-4` with `OS_CENSUS_OUT` on the final code).
