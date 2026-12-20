---
id: Q-SOCKNODE
kind: decision
title: "Where does the name of a bound AF_UNIX socket live: a node in the file tree, or an entry in the registry?"
area: session
horizon: long
blocked_by: []
refs: [OD398, USER-VIEW-SPEC, SKT6]
---

OD398 and USER-VIEW-SPEC section 8 say that `/run` is a writable area of the registry: `bind` publishes a name and `connect` opens it. Research for the `sockets` epic (2026-12-20) found that this does not give what programs expect:

- The registry has no directories, `stat`, `chmod` or `unlink` by path, and names may not contain `/`. Programs use all of these on socket paths.
- Only `/run` would work. X11 binds under `/tmp/.X11-unix`, and many daemons bind in their own directory.
- `PUBLISH` and `UNPUBLISH` check a right and not who published, so one program could take another's name.
- A name there forwards an open; a datagram sender needs the socket's own channel.

Choose:

- **(a) A socket is a node in memfsd's tree** (recommended; what Unix does). It works in `/run`, `/tmp` and any directory in memory. The directory's rights decide who may bind and connect. `stat`, `unlink` and `rename` come free, and the registry stays for system services. It amends USER-VIEW-SPEC 8 and the words "through the registry" in OD398.
- **(b) The registry, as decided.** It then needs per-session areas, ownership of names, directories, STAT, and an operation that hands out the channel itself.
