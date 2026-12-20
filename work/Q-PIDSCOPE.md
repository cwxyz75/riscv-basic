---
id: Q-PIDSCOPE
kind: decision
title: "Which PIDs may a program see and signal, given that the launcher puts each program in a job of its own?"
area: session
horizon: long
blocked_by: []
refs: [OD392, SGN6, USER-VIEW-SPEC]
---

OD392 says that a caller sees, waits for and signals only the PIDs in its own job subtree, as a Linux PID namespace does. Research for the `signals` epic (2026-12-20) found that jobs are not nested that way: the launcher gives every program a **sibling** job under the session's `apps` job
(`launcher.rs:271-276`). A program's own subtree is then itself and its `fork` children. It could not signal a program it started, and `ps` in a shell would show only itself.

Choose:

- **(a) A scope recorded when the process is registered** (recommended): the session by default, and a confined program's own scope when it is started confined. It gives what OD392 was after, and needs no change to jobs.
- **(b) Nest each program's job under its starter's.** Chains of starts then hit the job tree's depth of 16, and a program's limits would count everything it started.
