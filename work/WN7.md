---
id: WN7
kind: slice
title: "Supervisors and rt::io after the kernel's guarantee: a failed wait is a defect with its own exit code, never 'terminal gone' and never a spin"
area: session
horizon: long
complexity: L
change_risk: L
epic: signals
blocked_by: [WN3, WN4, WN5]
refs: [Q-FA9, OD422, FA9, SGN0]
---

After WN3 to WN5, `object_wait`, `port_wait` and `socket_read` cannot answer NO_MEMORY. No daemon gains a retry, a sleep or a
fallback for memory. What changes is that the remaining failures of a wait are told apart.

## The change

1. **`rt/src/io.rs:22-51`.** `read`'s result separates end of stream (`Ok(0)`, PEER_CLOSED) from a failed call (`IoError::Other`),
   which it already does; its doc gains "never NO_MEMORY (WN5)". No code change unless a caller below needs one.
2. **`daemons/src/session.rs`.** `read_line` (`1299-1340`) returns `Result<usize, LineError>`: `Ok(0)` from `io::read` is
   `LineError::Gone`; `Err(_)` is a new `LineError::Failed(status)`. `line` (`1343-1348`) passes it on. Where `Gone` exits 47
   (`1363`, `1533`), `Failed` exits a new code, 48, with one line naming the status. The session port's wait (`1127-1131`) keeps 42.
3. **`daemons/src/bin/netsup.rs:717-718`.** The loop tests `r.status`: OK and TIMED_OUT go on; any other status ends netsup with a new
   exit code (the next free in its list) and a line. Today it goes round with no deadline, which spins.
4. **`daemons/src/bin/volmgr.rs:684-691`** and **`init.rs:184-187`**: unchanged in behaviour; each gains the comment "not a refusal
   for room: the wait cannot be refused (WN3)".
5. Search `daemons/` and `rt/` for other loops that go round on a wait's error (`port_wait`, `object_wait` whose status is not
   read): fix each as step 3. List them in the PR.

## Not to do

No retry, back-off or restart policy for NO_MEMORY from a wait. No change to FA9's handling of a refused start or login.

## Acceptance

- **Host:** `daemons` tests: `a_failed_console_read_is_not_terminal_gone` (a fake serial whose read answers ACCESS_DENIED: exit 48;
  PEER_CLOSED: 47); `netsup_ends_on_a_failed_wait` (a closed port handle: it exits, it does not loop: bounded by a call count).
- **QEMU, one boot:** the session and network smoke tests pass.
- Default review.
