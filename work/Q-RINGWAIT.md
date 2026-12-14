---
id: Q-RINGWAIT
kind: decision
title: A futex wait on a shared ring inherits no priority and never hears that the peer died
area: ipc
horizon: long
refs: [SIO1, OD278, OD378, docs/reference/CONCURRENCY.md]
---
Raised building SIO1 (`rt::ring`, `epic/server-io`, PR #1086).

CONCURRENCY rule 3 says that what a thread waits for is certain to happen, and whoever does it inherits the waiter's priority. A ring wait does
neither: no priority is inherited (as with port and event waits), and a futex doorbell never reports that the other process died, so a wait with no
deadline on a dead peer hangs. A side that must hear of a dead peer has to wait on a port. OD378 records that this follows from the doorbells
OD278 names (a futex or a port packet). No program waits on a futex doorbell yet: netd and netdrv keep their event doorbells.

Choose:
- (a) accept it, and require whoever uses a ring to wait on a port (or with a deadline) where the peer can die;
- (b) a kernel change so that a shared futex wait ends when the peer dies, and perhaps inherits priority (not designed);
- (c) drop the futex doorbell from `rt::ring` and leave only the port doorbell.

**Bears on.** SIO2 and SIO3, which would be the first users.
