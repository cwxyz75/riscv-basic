---
id: WN4
kind: slice
title: "port_wait_many delivers in rounds of eight records from the stack: taking packets from a port allocates nothing"
area: ipc
horizon: long
complexity: M
change_risk: M
epic: signals
blocked_by: []
refs: [Q-FA9, SGN0, OF3, AB4, KT13]
---

## Today

A poll that finds `n` items allocates three buffers before it takes any: `out` and `undo` (`kcore/src/ipc_hot.rs:1728-1731`) and the
records' bytes (`ksys/src/wait.rs:228-231`; the hot copy, `write_records`, `kernel/src/user/hot.rs:1765`, and its `out` at `1928`).
A refusal is NO_MEMORY with nothing taken, or with the items put back (`ipc_hot.rs:1700-1709`). An empty port allocates nothing.
So a supervisor is refused exactly when it has an event to take.

## The change

1. `pub const POLL_ROUND: usize = 8` in `kcore/src/ipc_hot.rs`.
2. **`port_poll`** (`ipc_hot.rs:1684-1711`) takes `out: &mut PollRound` instead of `&mut Vec<PortItem>`, where
   `pub struct PollRound { items: [PortItem; POLL_ROUND], undo: [Undo; POLL_ROUND], n: usize }` lives on the **caller's** frame (about
   720 bytes; `Undo` becomes `pub(crate)` with a `Default`). `poll_prepare` (`1716-1733`) reserves nothing and caps `n` at
   `POLL_ROUND.min(max)`. `poll_all`, `poll_take`, `poll_report_in`, `poll_commit` and `poll_put_back` index the arrays. One round is
   what a poll is today: take under `PORTQ`, copy with no lock, commit or put back.
3. **The copy** writes one round from a stack buffer: `[u8; POLL_ROUND * PORT_PACKET_BYTES]` (384 bytes) when
   `rec <= PORT_PACKET_BYTES`; for a larger record size, each record's 48 bytes and then its zero tail from a `[0u8; 64]` constant in
   pieces. Both `write_records` (ksys and hot) change; `packet_records` takes a slice, not a `Vec`.
4. **The round loop** is the caller's, inside the port's admission (`port_poll_admitted`, `waits.rs:1128-1152`; `poll_admitted`,
   `hot.rs`): `got = 0; while got < cap { n = round(min(POLL_ROUND, cap - got), buf + got * rec); if n == 0 { break }; got += n;
   if n < POLL_ROUND { break } }`. `ksys::port_poll_many` (`wait.rs:188-215`) holds the loop for the full path; it still verifies the
   whole buffer once first (`198-203`). `ipc::port_poll_with` (`ipc.rs:8024-8047`) prunes once, before the first round.
5. **Failure of a round.** In the first round: the status, as today, nothing taken. In a later round (a copy that faults, a need
   posted for a pager's page): stop and answer the count already delivered; those records are committed. A need posted in a later
   round is taken and dropped by the caller as a refusal with records delivered (`no_need_left`, `trap.rs`, must find none).
   BUFFER_TOO_SMALL in a later round ends the loop, as inside one poll today (`ipc_hot.rs:1748`).
6. Put the new frames in functions of their own (`#[inline(never)]`, KT13) and check the stack census.

## Documents, same PR

`SYSCALLS.md`, `port_wait_many`: no NO_MEMORY; "records are delivered in rounds; a copy that fails after some were delivered answers
their count". `INVARIANTS.md` if it states a poll is one take.

## Not to do

No per-thread or per-port poll buffer. No change to the order of items or to the port's concurrency accounting. Do not hold `PORTQ`
across rounds.

## Acceptance

- **Host, `ksys/tests/wait_calls.rs`:** `a_poll_of_twenty_packets_delivers_them_in_order` (cap 20, 64 and 1);
  `a_copy_that_fails_in_the_third_round_answers_sixteen_and_leaves_the_rest` (the buffer's third piece unmapped after the check);
  `a_record_size_above_48_is_zero_filled`; the existing port tests unchanged.
- **Host, `ksys/tests/allocfail.rs`:** a `port_wait_many` scenario with packets queued: at every N the reply is OK (never NO_MEMORY)
  and the armed count is 0. Fails before at N = 1.
- **Host model:** `kcore/tests/socket_port_model.rs` and the port models pass; two pollers interleaving rounds each see oldest-first.
- **Suite, `-smp 2` and `-smp 4`:** `port_wait_takes_packets_with_the_heap_refusing` (`fault-alloc`, `arm_persist(1)`, hot and full
  path: the full path is forced as the existing tests force it).
- Default review, own PR; lock census not needed (no lock or wait changes), stack census yes.
