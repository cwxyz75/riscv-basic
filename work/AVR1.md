---
id: AVR1
kind: slice
title: "async-vmo 1: a pager's waiters are an index by (VMO uid, page), not a walked list; a full request channel is written to when the pager reads it"
area: kernel
horizon: long
complexity: H
change_risk: H
epic: async-vmo
blocked_by: [LLIM0, QDEF0, VID0]
refs: [AVR0, OD416, OD415, KERNEL-V1-SPEC, CONCURRENCY, INVARIANTS, T354, T370]
---

**What.** `kcore::pager` keeps a pager's waiters as one list in arrival order, and every rule walks it: `link` and `cancel` (`find_key`),
`claim` (the oldest unsent), `claim_done` (the sending one), `end_where` (every node against a predicate), `count`, `has_unsent`,
`pending_pages`. Today the list holds only threads, so the user-thread backstop bounds it. AVR2 adds waiters with no thread, bounded by
memory alone, so the list becomes an index first (KERNEL-V1-SPEC, second amendment of 2026-12-16, items 6 and 7). This item changes no
system call's contract.

**Starts after** the combined `epic/libc-limits` and the `vmo-ids` epic are on `main` (AVR0): the key uses the VMO uid of OD415, and
VID1 edits the same records.

## Design

1. **The index** (`kcore::pager`, pure, over a trait as today so the host model and the kernel's intrusive nodes share the rules):
   - an ordered map of **page entries** keyed by `(vmo uid, page)`. It is an intrusive balanced tree (parent links, no recursion, no
     allocation): the tree node is embedded in the waiter record, which is on a thread's stack today and in a request's record in AVR2.
     The first waiter of a page is the tree's node for it; later waiters of the same page hang on a doubly linked chain from it. When
     the node's holder leaves and the chain is not empty, the next waiter takes its place in the tree in O(1) (same key: a node
     replacement, no rebalancing).
   - the request state of today (`REQ_NONE`, `REQ_UNSENT`, `REQ_SENDING`) belongs to the **page entry** (its tree node), not to whichever
     waiter is oldest; a hand-over of the tree position carries it.
   - a first-come doubly linked list of the entries whose request is unsent; `claim` pops its head; the entry being sent is remembered
     by the head (`sending`), so `claim_done` finds it without a walk.
   - a count of waiters and of pages, kept as they change (for `count`, `pending_pages` and the diagnostics).
2. **Costs** (n = pages waited for at that pager): `link`, `cancel` O(log n); `claim`, `claim_done`, `has_unsent`, `count` O(1);
   ending a range (a supply, a failure, a shrink: all pages of one VMO at or above a page, or in a range) O(log n + waiters ended), in
   batches of `BATCH` a hold as today; ending everything (the pager's death or destruction) pops the tree's first entry each time.
   `end_where`'s predicate over every node goes: each ender names a key range.
3. **The lock** is unchanged: the index is under the pager object's `OBJ`, the look at the page under the family's `VMO` inside it where
   today's code does so (P7). No new class, no new nesting. `klock::waitlist` becomes the intrusive tree and chain with the same
   safety argument (a node is unlinked under the lock by its ender, whose result store is its last touch, or by its own leave).
4. **A full request channel.** Today an unsent request is tried again by each waiter's 10 ms tick. Add the event: the user end of a
   pager's request channel carries a mark (an atomic on the channel end, set under the pager's `OBJ` while the pager has an unsent
   request); a `channel_read` (hot or full path) that takes a message from a marked end calls `pager_flush` for that pager **after its
   section, holding no lock**. The reader is the pager's own thread, so the work is charged to who caused it. The mark is read with no
   lock on the read path (one load; CONCURRENCY rule 7). A thread's wait keeps its tick (T354); the tick no longer has anything to do
   for a full channel, and the test below holds without it.
5. **A pager's death** is unchanged: the memory worker's `PAGER_DEATHS` unit after the user end's last handle goes, and a write that
   meets the closed end.

## Acceptance check (written first)

1. Host, `kcore/tests/pager_index.rs`: a seeded model of 200,000 random `link`, `cancel`, `claim`, `claim_done`, end-range and
   end-all operations over the index and over today's `VecWaiters` rules kept in the test as the reference: the same requests in the
   same order, the same waiters ended with the same results, every waiter ended exactly once; after every step the tree's balance,
   parent links and key order, the chains, the unsent list and the counts.
2. Host, step counts (fails today): a counter of nodes visited; 1,000 and 100,000 waiters on distinct pages of 100 VMOs; 1,000 seeded
   operations of each kind; at most `4 x log2(n) + 16` visits each at both sizes, and `claim` and `claim_done` at most 4.
3. Suite, `a_full_pager_channel_is_written_when_the_pager_reads`: a pager that does not read; more than `EXC_QUEUE_MSGS` threads fault
   distinct pages; the test's pager reads one message and, **with the waiters' tick disabled by a test feature**, sees the next request
   arrive; then supplies everything. Mutation: remove the flush after the read; the test stalls and is failed by the harness's own
   watchdog diagnostic, not by a timeout in the test.
4. The existing pager, swap, writeback and `fault-pager-no-claim` control tests pass unchanged.

Mutation checks (PR description): make a range end walk from the tree's first entry (the step test at 100,000 fails, the model
passes); drop the hand-over of the request state when the tree's node leaves (the model fails: a page is never requested).

## Documents in the same PR

INVARIANTS (the pager rules and the `OBJ` row's text for the pager's index; no order change), SYSCALLS (`pager_create`: "written when
there is room" now names the pager's read), TEST-TOOLS (the new tests), LOCK-ALLOW only if the census asks (it should not: no
one-instance class is touched), the docs check's atomics table for the mark.

## Review and gates

Fable, own PR. The change touches kernel locking paths (a new take of a pager's `OBJ` after `channel_read`): one `make os-ktest-4` with
`OS_CENSUS_OUT` and `scripts/lock_census.py check`, and the one-hart kernel-shard boot (a wake path), before the PR is opened; say so
in the PR.
