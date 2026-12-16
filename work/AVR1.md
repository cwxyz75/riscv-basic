---
id: AVR1
kind: slice
title: "async-vmo 1: a pager's waiters are an index by (VMO uid, page), not a walked list; a full request channel and a pager's death are events, and a wait for a pager's page has no deadline"
area: kernel
horizon: long
complexity: H
change_risk: H
epic: async-vmo
blocked_by: [LLIM0, QDEF0, VID0]
refs: [AVR0, AVR6, OD416, OD417, OD415, KERNEL-V1-SPEC, CONCURRENCY, INVARIANTS, T354, T370]
---

**What.** `kcore::pager` keeps a pager's waiters as one list in arrival order, and every rule walks it: `link` and `cancel` (`find_key`),
`claim` (the oldest unsent), `claim_done` (the sending one), `end_where` (every node against a predicate), `count`, `has_unsent`,
`pending_pages`. Today the list holds only threads, so the user-thread backstop bounds it. AVR2 adds waiters with no thread, bounded by
memory alone, so the list becomes an index first (KERNEL-V1-SPEC, second amendment of 2026-12-16, items 6 and 7).

**And the tick goes** (owner, 2026-12-16; OD417; KERNEL-V1-SPEC's third amendment of that day). A thread's wait for a pager's page
(`pager_wait_page`, `kernel/src/user/pagers.rs`: every page fault and every `vmo_read` or user copy that meets an absent page) sleeps
with a 10 ms deadline (`TICK_NS`) and at each one `ksys::pager::pager_wait_tick` polls for three things that have no event: a request
the full channel refused, the death of the pager's reader, and a swap read that cannot start. This item gives the first two their
events and takes the deadline off every wait that is not for a swapped-out page; AVR6 does the third and deletes the tick. The only
contract that changes is `pager_create`'s text on when a dead pager's waiters are answered.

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
   lock on the read path (one load; CONCURRENCY rule 7). **No wake is lost**: whoever leaves a request unsent stores the mark and
   then tries the write once more; the reader takes its message and then loads the mark (both `SeqCst`): one of the two sees the
   other. The flush writes the unsent requests first-come off the unsent list, with no walk.
5. **The kernel's write refuses only for a full queue or a closed peer.** `kernel_write` can answer `ShouldWait`, `HotError::Full`,
   `NoMemory` and a refusal by the pager's job, and today every one of them is "try at the next tick". A pager's queue keeps room for
   `EXC_QUEUE_MSGS` messages, paid for at `pager_create` (`channel_reserve_queue`, `queue_room_bytes`): the write is charged to that
   room and to nothing else, so it cannot be refused for quota or memory. **First step of this item:** a `ksys` test per status
   `kernel_write` can return on a pager's end (a queue at its room; a pager's job at its queued-data and kernel-byte limits; a
   capacity the server set with `channel_set_capacity`, KLIM6; the first message of an end, KLIM15's full path), each showing the
   refusal is "full" or cannot happen. A refusal that is neither is removed here. This is T370's suspect; see "T370" below.
6. **A pager's death is the close's own act.** Today the close of the user end's last handle bumps a count (`CLOSE_PAGER`) and the
   memory worker's `PAGER_DEATHS` unit walks **every job's pagers** to find which one died (`pager_deaths_run`), and each waiter's tick
   looks too. Instead: the kernel's end of a pager's channel names its pager (the object and its generation, set at `pager_create`);
   the close that takes the user end's last reader away carries out `pager_died` for that pager **after its section, with no lock
   held**, in batches of `BATCH` with a preemption point between batches (`handle_close` and a process's teardown are sliced
   already). `pager_deaths_run`, `next_pagers`' use by it, the `CLOSE_PAGER` count and the `PAGER_DEATHS` unit go; the jobs' index of
   pagers (KLIM11) stays only if the leak checks still read it. A write that meets the closed end still carries the death out
   (idempotent: `alive` is cleared first under the pager's `OBJ`). **No wake is lost**: a wait registers under the pager's `OBJ` only
   while `alive`; the death clears `alive` in a hold and ends every registered waiter after it; a wait that comes later is refused
   PEER_CLOSED at its begin. The cost is the dead pager's own waiters, whatever other pagers and waiters exist.
7. **The wait has no deadline.** `pager_wait_page` sleeps until its node has a result, its process is ending, or (in a call) the
   thread is interrupted: `wait_prepared` with no deadline. The one exception left by this item is a wait for a page **out on swap**
   (`swap_page`) and the room wait (`ROOM_VMO`), which keep `TICK_NS` until AVR6. `pager_wait_leave`'s `Leave::Gone` branch (the
   pager's object is gone; the waiter sleeps for the destroyer's result with the same 10 ms deadline) loses its deadline too: the
   destroyer stores every node's result and wakes its thread, which the model below holds.
8. **Work classes** (KW1; SYSCALLS' table): the flush after a read is `capped(EXC_QUEUE_MSGS)` (it can write no more than the room
   the read left); a death is `sliced(waiters, 16)`; a wait's begin and leave are `const` plus the index's logarithm. **No path here
   takes a lock with one instance**: the pager's `OBJ`, the channel end's `OBJ` and the family's `VMO` only, never two `OBJ` at once.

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
4. Host, the lost-wake models: `kcore/tests/pager_events_loom.rs` (loom: the mark's store-then-write against the reader's
   take-then-load; a wait's register-while-alive against the death's clear-then-end) and `ksys/tests/pager_events.rs` (shuttle: a
   waiter beginning, a supplier, a failer, a reader making room and a closer, in every order the explorer finds; **the waiter has no
   deadline in the model, and a schedule in which it never wakes is the failure**).
5. Suite, one test per condition, each with the wait's deadline gone (they stall today if `TICK_NS` is made infinite, which is the
   first thing to watch): the full channel (3); `a_dead_pagers_waiters_are_answered_at_its_close` (threads faulting on a pager's
   pages; the pager's process is killed; every waiter takes its exception; `debug_stat` shows no `PAGER_DEATHS` unit ran);
   `a_destroyed_pagers_waiters_leave` (`Leave::Gone`).
6. Host, step counts of the death: 1 and 10,000 other pagers, each with waiters; one pager's close costs the same.
7. The existing pager, swap, writeback and `fault-pager-no-claim` control tests pass unchanged.

## T370

T370 is a stall with a pager wait whose request was never written (`req 0`), left to this tick to retry. Before changing anything, run
T370's reproduction loop (`OS_SHARD=k OS_SMP=4` release boots, logs kept, `stalldiag`'s pager line extended with the last write's
status as T370 asks): **at most 20 boots, one at a time, each under the harness's own deadline** (TESTING.md's bounded loops). Run the
same 20 after the change. Say in the PR what each showed. A stall seen before names the refusal; a stall after is this item's defect.
Do not close T370: a count of green boots closes nothing (rule 11); if the first step of design item 5 finds a refusal that never
cleared, say so in T370's text as the cause named.

Mutation checks (PR description): make a range end walk from the tree's first entry (the step test at 100,000 fails, the model
passes); drop the hand-over of the request state when the tree's node leaves (the model fails: a page is never requested); load the
mark before taking the message (loom: a request never written); end the waiters before clearing `alive` (loom: a waiter registered
after the sweep sleeps for ever); find the dead pager by the walk of the jobs (the step count at 10,000).

## Documents in the same PR

INVARIANTS (the pager rules, PG1 and P7's text, the `OBJ` row's text for the pager's index; no order change), SYSCALLS (`pager_create`:
"written when there is room (retried every 10 ms by the waiters)" names the pager's read, and a dead pager's waiters are answered by
the close, not "within 10 ms"; the work classes above), TEST-TOOLS (the new tests), LOCK-ALLOW only if the census asks (it should not: no
one-instance class is touched), the docs check's atomics table for the mark.

## Review and gates

Fable, own PR. About 1,400 to 1,800 lines (the index and its tests about 1,000; the two events, the deadline and their models the
rest). The change touches kernel locking paths (a new take of a pager's `OBJ` after `channel_read` and after a close): one `make os-ktest-4` with
`OS_CENSUS_OUT` and `scripts/lock_census.py check`, and the one-hart kernel-shard boot (a wake path), before the PR is opened; say so
in the PR.
