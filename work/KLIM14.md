---
id: KLIM14
kind: slice
title: "A channel end's capacity has a minimum of one maximum message (bytes, 253 handles, overhead), so WRITABLE means any legal write fits"
area: kernel
horizon: long
complexity: M
change_risk: M
epic: kernel-limits
blocked_by: [KLIM6]
refs: [KLIM0, KLIM6, OD269, OD406, OD407]
---

**Owner proposal (2026-12-15), after the KLIM6 review.** KLIM6 (PR #1135) defines WRITABLE as "room for `min(MAX_MSG_BYTES, capacity -
MSG_OVERHEAD)` bytes with no handles", and accepts any capacity from `MSG_OVERHEAD + 1`. Two defects follow:
1. A write that carries handles costs 24 bytes more per handle than WRITABLE promised, so a sender can see WRITABLE and then SHOULD_WAIT.
   A waiter that retries on WRITABLE can loop without sleeping.
2. A channel set to a small capacity can never accept a legal message of the maximum size: the sender waits forever for room that cannot exist.

**The change.** `channel_set_capacity` refuses (INVALID_ARGS) any `bytes` below `CHANNEL_CAPACITY_MIN`, one derived constant:
`MAX_MSG_BYTES + MAX_MSG_HANDLES * HANDLE_COST + MSG_OVERHEAD` (65,536 + 253 x 24 + 648 = 72,256 today). Then:
- an empty queue accepts every message the ABI allows;
- WRITABLE is plainly "room for `CHANNEL_CAPACITY_MIN` bytes of cost", at every valid capacity, so a write after WRITABLE is never refused for
  room (it may still be refused for other reasons, which the call lists); the `min(...)` of today's rule goes;
- a capacity is a limit, not a reservation: nothing is charged or allocated for the minimum itself.

**Work.**
- The constant (derived, in `abi` or `kcore`), a test that pins its value and that it moves with `MAX_MSG_HANDLES`, `HANDLE_COST` and `MSG_OVERHEAD`.
- The range check in `channel_set_capacity` and the default (212,992 stays above it).
- WRITABLE's rule in the channel code and in `hot` reads and writes; the signal is re-derived as before when the capacity changes.
- A kernel write to an end (a pager request) now always fits an empty queue: remove the "a pager that sets a capacity below one request is refused,
  and its waiters retry" case and its text.
- Tests: `small_capacity_still_raises_writable` is rewritten (the smallest legal capacity is raised when the queue is empty and a maximum
  message with 253 handles fits); a new test that after WRITABLE a maximum message with 253 handles is accepted at the minimum capacity; a
  `channel_set_capacity` test that `CHANNEL_CAPACITY_MIN - 1` is INVALID_ARGS.
- SYSCALLS (`channel_set_capacity` range, the WRITABLE rule), INVARIANTS WR1, `syscall-tests.tsv`.

**Acceptance check (written first).** Suite: `a_maximum_message_with_253_handles_follows_writable_at_the_minimum_capacity`. Host: the constant and
the range.

**Review and gates.** Opus (it removes a rule). Lock census only if a lock or wake path moves.
