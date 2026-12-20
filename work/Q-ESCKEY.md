---
id: Q-ESCKEY
kind: decision
title: "Which key always ends the foreground job, even when the program ignores every signal?"
area: session
horizon: long
blocked_by: []
refs: [OD263, T149, SGN10]
---

With POSIX job control a program may catch or ignore Ctrl-C, Ctrl-\ and Ctrl-Z, and turn the keys off altogether. T149 asks for a way out that the program cannot take away, without a timer or a "press twice" rule.

Choose:

- **(a) Ctrl-], taken by the console before any program sees it, changeable in the profile** (recommended). It is telnet's escape key, and few programs use it; vi does, for tag jumps, so someone who lives in vi changes it.
- **(b) The serial line's BREAK condition.** No program loses a key, but many terminal windows cannot send it.
- **(c) No such key:** end the job from another session, as on Linux.
