---
id: Q-EXEC-PIN
kind: decision
title: Whoever may read and run a file can keep it from being written: is that wanted?
area: fs
horizon: long
refs: [OD426, OD517, DL4]
---

**Seen (the review of DL4 slice C, PR #1732, 2027-01-01).** A client with READ and EXECUTE on a connection (which goes with READ by default, read-only mounts and confine grants
included, and whatever the file's x bit says: OD517) can make the exec form of `GETVMO` of any file nobody has open for writing and keep the File (about 1 KiB of its account's
held bytes). From then every open for writing, truncating open and `SETSIZE` of the file is `ETXTBSY` until it lets go: a reader of a log or a database file can stop its writers.
`rename` over it still works. Linux needs execute permission on the file and a real `execve` for the same.

**Options.** (a) Leave it: EXECUTE is the right to run, and running pins. (b) Refuse the exec form of a file without the x bit (takes back part of OD517). (c) Let only
connections made for a program carry EXECUTE by default, and take it from read-only grants.
