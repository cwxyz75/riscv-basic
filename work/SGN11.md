---
id: SGN11
kind: slice
title: "The shell follows its jobs by events alone, background jobs that touch the terminal stop, and the last sleeps and polls leave the shell"
area: shell
horizon: long
complexity: M
change_risk: M
epic: signals
blocked_by: [SGN10]
refs: [SGN0, OD124, T18, T31, T34, T152]
---

## Today

The shell still polls: `idle` caps its wait at 100 ms (`sh.rs:1473`), `wait_any` naps 2 ms (:2414), `wait_timeout` slices 20 ms (:2433), pumps wake every 20 ms (:1046, :2553), `finished` naps up to 2 s (:2938), a control reply has a 2 s limit (:760), and `job_list` looks at every job (:2829).

## The change

| Where | The event that replaces it |
|---|---|
| `idle` | the console's control channel bound to the shell's port |
| `wait_any`, `wait_timeout` | child events from the process server (SGN7); the timed one waits to the user's own time |
| the pumps | READABLE, WRITABLE and PEER_CLOSED of the streams they move |
| `finished` | the pump's own end, as a message |
| the 2 s reply limit | the reply, or PEER_CLOSED |
| `job_list` | a list of jobs with news, filled by child events; a finished job is told at the next prompt |
| `nap(5000)` near :2966 | read what it is for; name its event |

1. **SIGTTIN and SIGTTOU.** `consoled` publishes the foreground group in a read-only page each terminal client maps. libc compares its own group before a terminal read (and a write under `TOSTOP`) and sends itself the signal; an ignored or blocked SIGTTIN, or an orphaned group, is EIO. A Rust program that skips the check can read: the terminal is one stream, and this is an agreement, as job control is. Write that down.
   A reader already asleep when its group loses the terminal is woken by a bit `consoled` sets on the terminal's socket (IPK1), and checks again.
2. A SIGTSTP handler runs, since the stop is now a signal. The status of a stop names the real signal. Stop requests in pumps and functions work, since they go to the group.
3. `jobs`, `fg`, `bg`, `wait`, `disown` over the group.

## Acceptance

- `scripts/check_docs.py` gains a rule: no `nap`, `sleep` or capped wait in `sh.rs` outside the `sleep` builtin.
- **Suite:** `an_idle_shell_makes_no_system_call_for_ten_seconds` (by its counter over virtual time), `a_background_reader_stops_with_sigttin`, `a_reader_that_loses_the_terminal_stops`.
- **Shell test:** a vi-like program's SIGTSTP handler restores the screen; a finished background job is told once, at the prompt.
- T18, T31, T34 and T152 are struck. Default review.
