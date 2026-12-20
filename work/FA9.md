---
id: FA9
kind: slice
title: "The supervisors on falloc: init, sessiond (session.rs, profile), volmgr and netsup's supervision; startup aborts through or_abort, while a restart or a login that is refused fails that one restart or login and the supervisor keeps running"
area: session
horizon: long
complexity: M
change_risk: M
epic: falloc
blocked_by: [FA5, SKT0]
refs: [FA0, FA1, FA4, FA5, OD422, NR11]
---

**The owner's ruling (2026-12-17, OD422):** startup may abort. A restart or a login is not startup: a refusal fails that one restart
or login, and the supervisor keeps running.

## Today (research of 2026-12-17)

- **init:**
  - production runs only `run_sessiond` (init.rs:49-52, :1178-1262), which is startup and then a wait;
  - about 85 of its allocation sites are the `repl` test harness and demos (`console_session`, `sessions_test`, `terminal_demo`).
- **sessiond and `session.rs`** (1,130 lines, the largest by count):
  - `read_image` copies the whole boot image with `vec![0; size]` (sessiond.rs:26) at startup;
  - `start_stack` (session.rs:236-717) allocates roles, handles, arguments, `format!` strings and `pending` pushes **on each login or
    restart**;
  - `choose_profile`, `line` and `ask` use `String`.
  - It also depends on `profile` and `data`.
- **volmgr:**
  - startup discovery;
  - `start()` (:218-280: handles, roles, `format!` names, arguments), run again when an fsd restarts (:445-482).
- **netsup** (non-network parts):
  - the startup claim, `secret_env` and the first spawns;
  - the restart path, which runs `spawn_driver` and `spawn_netd` again (:357-420, :954-1010) and pushes to `pending` and `due`
    (:693-827);
  - a status reply built from `vec![0; 8]` plus extends (:872-908).

## The change

1. **Split each supervisor's code into startup and steady state** at the point where it starts serving or waiting. Startup uses
   `or_abort("what")` on each falloc result. FA2's table counts them per daemon.
2. **Restart and login paths are fallible end to end.**
   - **Reserve at startup what a restart needs again.** A restart builds the same roles, handle lists and arguments each time, so build
     the reusable parts once and keep them: an `FVec` of roles, a reserved argument buffer, and `pending` and `due` with room for the
     supervised set.
   - A restart that still needs a fresh allocation (a new handle list) reserves it first. On NO_MEMORY, the restart is **not** made:
     the supervisor records the child as "down: restart refused for memory", logs it, and its status reply says so.
   - It does **not** try again by itself, whether on a timer or by waiting for memory to turn up (CONCURRENCY rule 4: a shortage
     now is a failure now). The restart is made again only when something asks for it: the supervisor's own next restart of that child
     for another reason, or an operator's request through its control channel (netsup's, volmgr's).
   - A **login** (`start_stack`) refused for memory fails that login with a message on the console, and sessiond stays up for the next.
3. **Strings:** `choose_profile`, `line` and `ask` use `FString` with fixed caps (a line is at most the console's `CANON_MAX`);
   `format!` becomes `try_format!`.
4. **`profile` and `data`**, if FA4 left them: on falloc here.
5. **init's test harness and demos** (`repl`, `console_session`, `sessions_test`, `terminal_demo`) are not production. Move them out of
   the init daemon into a tool binary in `init/` (for example `initdemo`), so the daemon holds only `run_sessiond` and what it calls.
6. **netsup's status reply** is built into one reserved buffer.

## Acceptance

- **Suite:**
  - `a_restart_refused_for_memory_leaves_the_supervisor_running`: netsup, with netd killed while netsup's job is at its limit. netsup
    stays up and reports netd down: restart refused for memory. A restart asked for through netsup's control channel after memory is
    freed brings netd back.
  - The same for volmgr and an fsd.
  - `a_login_refused_for_memory_leaves_sessiond_running`.
- **Host:** `failalloc` sweeps for the pure builders (roles, arguments) if they are split into a testable module.
- init, sessiond, volmgr and netsup's supervision leave the not-yet list. The `or_abort` table lists each startup abort with its reason.
