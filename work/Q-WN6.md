---
id: Q-WN6
kind: decision
title: "channel_call, after its request was delivered, is refused the room to take the reply: what does it answer?"
area: ipc
horizon: long
refs: [Q-FA9, WN6, OD451, CALL3, T354]
---

Taking a reply can need room for up to 253 reference notes and 253 removed-handle notes (about 12 KB). The caller gives that room
back while it sleeps and makes it again on waking. Today, refused, it waits for memory in a loop (`waits.rs:27-41`), which rule 4
forbids. The request cannot be taken back: the server has read it.

(a) **The call is kept and answers NO_MEMORY with its id in `a3`**; `channel_call_resume` takes the reply later. Nothing is lost,
    nothing waits. It reuses CALL3 as INTERRUPTED does. New meaning of an existing status: ABI minor. **Recommended.**
(b) **The caller holds the room while it sleeps.** No new answer, but about 12 KB of kernel heap for every thread asleep in a call,
    charged to nobody.
(c) **Leave the wait, under T354.** The wide rule then has one named exception.

Blocks WN6.
