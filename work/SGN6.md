---
id: SGN6
kind: slice
title: "A process server gives every process a PID that means the same everywhere, and knows each caller by the connection it was given"
area: session
horizon: long
complexity: H
change_risk: H
epic: signals
blocked_by: [FA0]
refs: [SGN0, OD392, OD435, OD441, S11-PROCSRV, T131, T136, USER-VIEW-SPEC]
---

## Today

PIDs come from three places that collide: the shell's counter, passed in the environment (`sh.rs:1398`, :1963); a process koid for a `fork` child (`fork.rs:246`); and 1,000,000 up for failed starts (`spawn.rs:24`). A `fork` child is known to nobody but its parent. `procd` shows what one shell tells it.

## The change

1. **`pidd`**, a system daemon on `falloc`, one for the machine, started by `init` before any session. `procd` stays the `/proc` renderer and reads from it. Its core is a pure crate `pidtable`.
2. **An entry:** PID, process handle, parent, group, session, scope, the sets of caught, ignored and blocked signals, pending signals, and the connection. **Indexes**, so that nothing walks all processes: PIDs (a map; numbers rise to 2^22 and wrap past live ones), and intrusive lists for a parent's children, a group's members, a session's groups and a scope's members.
3. **Registering, in two steps**, the same for `fork`, `posix_spawn` and the shell:
   - `RESERVE(flags)` on the **parent's** connection gives a PID and a new connection. That connection goes into the child's startup as role `Process`, or is in the table `fork` clones.
   - It also gives a **one-use bind token**, a channel end. Whoever makes the process sends `BIND(process handle)` on it **before `process_start`**: libc for `fork`, and **the launcher for a started program**, since the asker gets the handle only after the program runs (`rt/src/spawn.rs:399`). The token goes in the spawn request beside the bundle; a launcher that cannot bind does not start the program.
   - The server checks that no entry has that koid. Signals sent between the two are kept.
   - A reservation goes when its token closes unused. So an asker that dies after the launcher has the request leaves a program with its PID, an orphan like any other.
   - A `fork` child's entry starts with its parent's caught, ignored and blocked sets; a started program's with the caught ones back to default. Else a default SIGTERM would end a child that has a handler.
   - The server knows a caller by **the port key of its connection**. No message carries a PID as proof.
4. **Scope (OD435, refined by OD441).** Each entry records the scope it was registered in: its parent's, which starts as the session's.
   - A **new scope** is made only by `RESERVE` with the flag `NEW_SCOPE`, which a sandboxing command asks for. The default confined namespace of USER-VIEW-SPEC Q12 makes no new scope, so the shell sees, waits for and signals its jobs. A new scope is nested in the reserver's scope, and everything the program starts is in it.
   - **Scopes nest like Linux's PID namespaces.** A lookup succeeds when the target's scope is the caller's or nested inside it, never upward: the starter of a new scope sees and signals into it, and the program inside cannot see out. Out of view is ESRCH.
   - **The check is O(1).** A scope records its depth and a fixed array of its ancestors (`ancestors[0..depth]`, itself at `ancestors[depth]`). The target is in view when `target.depth >= caller.depth` and `target.ancestors[caller.depth] == caller.scope`. No climb, no look at jobs.
   - **Depth is at most 32**, Linux's limit for nested PID namespaces. A `NEW_SCOPE` beyond it is refused (the reserve fails, nothing is registered). The array is fixed at 33 entries, so a scope's size does not depend on its depth.
   - A scope also keeps an intrusive list of the scopes nested directly inside it, so that `kill(-1)` (SGN7) walks the target set's own lists and nothing else.
   - **The root scope** is `init`'s, holding what `init` starts outside sessions. It contains every scope, so by the rule above it sees every process; there is no separate system-wide view. sessiond's connection makes a session's scope, nested in the root.
   - **`/proc`** shows the reader's scope and the scopes nested inside it. `cmdline`, `environ`, `maps` and the other entries that show a process's environment, command line and memory are shown to any reader whose scope sees the process. No handle rights are involved: a scope is one session, which is one account, so this matches Linux's same-user rule.
5. `getpid`, `getppid`, `getpgrp` are answered once at start from the server's hello and cached; `getppid` is refreshed by the reparenting event (SGN7).
6. Delete the shell's and libc's numbers, the `PID` and `PPID` variables, and the shell's messages to `procd`. Fix `/proc/self`: the launcher tags a program's `/proc` connection with its PID.
7. **If `pidd` dies** its state cannot be rebuilt: `init` ends the sessions and starts again, as Linux does when PID 1 dies. A daemon that answers NO_MEMORY and lives (OD422) is why this is acceptable.

## Acceptance

- **Host:** `pidtable/tests/model.rs` against a plain reference: PIDs unique among the living, lists exact after random reserves, binds, exits and reparenting. **Work count:** registering and looking up cost the same at 10 and 100,000 processes, and a lookup costs the same at scope depth 1 and 32. The model checks the nesting rule against a reference that climbs the parent chain. `failalloc` sweep.
- **Suite:** `a_program_can_signal_what_it_started` (jobs are siblings, so this fails under the job-subtree reading), `a_confined_program_sees_only_its_own` (started with `NEW_SCOPE`: it cannot see its starter or the shell), `a_starter_sees_and_signals_into_the_scope_it_made`, `a_job_in_the_default_confined_namespace_is_in_the_shells_scope`, `a_new_scope_past_depth_32_is_refused`, `proc_environ_is_shown_to_a_reader_whose_scope_sees_the_process_and_refused_out_of_it`, `a_pid_is_the_same_to_parent_child_and_shell`, `a_forked_childs_child_is_listed_in_proc`, `a_program_cannot_bind_a_process_it_does_not_hold`, `an_unused_reservation_goes`, `an_asker_that_dies_midway_leaves_no_program_without_a_pid`, `a_forked_child_with_its_parents_handler_survives_sigterm`.
- `ps` shows `fork` children. T131 (1), (2), (5) and T136 (4) are struck. **Fable review**: it is an authority.
