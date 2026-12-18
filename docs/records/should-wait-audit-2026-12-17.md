# SHOULD_WAIT audit, 2026-12-17

The owner asked for this review while planning the no-retry epic (NR0, OD419). T354 had asked whether SHOULD_WAIT ("would block")
ever means "call again". The audit covered every SHOULD_WAIT in `docs/reference/SYSCALLS.md` as of `main` at 0b19c9a1. The kernel's
producers are `ksys/src/wait.rs`, `kcore/src/ipc.rs`, `kcore/src/ipc_hot.rs`, `ksys/src/pager.rs`, `ksys/src/swap.rs`,
`ksys/src/iodomain.rs` and `kernel/src/user/{waits,pagers}.rs`.

**The rule.** SHOULD_WAIT is right only when the call was asked not to block, or blocks by nature only on another call, and the state
it reports will not change until something happens that a waiter can wait for: a signal, a futex wake, or a ring entry. It is wrong
when it means "something is in the way for a moment, call again", and it is also wrong when a signal says "ready" while the read
says "would block".

| Call | SHOULD_WAIT when | Verdict |
|---|---|---|
| `channel_read`, `channel_read_txid` | the queue holds nothing the read can take | right as an answer. **Wrong pairing with the signal**: READABLE (and PEER_CLOSED) stay up while the only message is held by another read, so a reader woken by them is refused again and again (OSP4, IPF1). Fixed by NR8 |
| `channel_write` | the peer's queue has no room for this message (WRITABLE's rule, OF3) | right: WRITABLE is the event |
| `channel_call` (request half) | the queue is full | right |
| `channel_call` (reply half) | never | right |
| `channel_reply_wait` | the write half's full queue | right |
| `socket_read` | the buffer is empty | right; NR8 confirms READABLE has no claimed state |
| `socket_write` | the peer's buffer is full | right; the case another socket's room ends is already not SHOULD_WAIT |
| `futex_wait`, `futex_requeue` | the word differs from `expected` | right: an answer about the word |
| `futex_lock_pi`, `futex_unlock_pi` | the word changed under the call `SETTLE_TRIES` (16) times in a row, "call again" | **wrong**: a RETRY by another name. NR7 retries inside the kernel |
| `iodomain_fault_read` | the fault ring is empty (also for a moment while DEVICE_FAULT is up, and the read clears it) | right: the read lowers the signal, so there is no spin |
| `pager_fail`, `swap_done` | refuse SHOULD_WAIT as a failure status a pager gives | not a syscall answer; unchanged |

No other status was found that means "call again" once RETRY is gone. BAD_STATE, QUOTA, NO_MEMORY, TIMED_OUT and INTERRUPTED each
report a state or an outcome. The kernel's own retries and waits after a refusal for room are T354's: `help_after_refusal`,
`retry_after_reclaim`, `swap_make_room`, `room_restart`, `wait_move` (BAD_STATE after four tries, which may be one), the collector's
sleep, and `wait_prepared`'s poll. They were not part of this audit.
