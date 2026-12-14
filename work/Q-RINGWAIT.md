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

**Recommendation** (agent, 2026-12-14; the decision is the owner's). (c), with the doorbell moved onto the ring's channel, plus a
narrower rule 3 for rings, which needs the owner's approval.
- **What the kernel can promise.** It can report a peer's death, never that a live peer will make progress: a live but stuck peer hangs
  any wait, under every option and in every OS. Inheritance has a definite target only where a single known thread will do the work
  (a call, DC1; a PI lock holder; a walker, OD284). A ring has no such thread.
- **Against (a).** It leaves a trap in the library, against OD379's "one outcome, liveness as handles".
  - **Worst case:** a futex wait across processes with no deadline hangs forever and silently when the peer dies.
  - **The usual fix makes it worse:** a deadline as a backstop, which breaks rule 2 and becomes polling. NET-SPEC 5.5's 10 ms safety
    poll is that outcome already (noted only; the spec is unchanged).
  - **Real OSes:** Linux's shared-memory transports (PipeWire, Wayland shared memory, DPDK's ring library) pair a futex or eventfd
    doorbell with a socket for liveness, by convention.
- **Against (b).** A futex is keyed by memory object and offset, so the kernel has no peer to watch.
  - **Waking every waiter when any mapper dies** gives spurious wakes with nothing to re-check, so the wait still hangs; unrelated
    mappers and `fork` children trigger them.
  - **A "death word" the kernel writes on exit** (Linux's `CLONE_CHILD_CLEARTID`, robust futexes) needs the dying side to register it,
    which an untrusted peer can skip. A waiter-registered version is new ABI after the freeze that reinvents PEER_CLOSED on a port
    binding, and needs pinned pages and a quota for its registrations.
  - **Priority** has no target, and no real OS donates through doorbells (Linux's inheritance is for PI lock words only; Zircon's ports
    and fifos inherit nothing).
- **The recommendation.**
  - **A ring between processes is a shared VMO plus a channel.** The channel's PEER_CLOSED is the death notice, and the channel carries
    control messages. The doorbell and the channel are both bound on the waiter's port, so one `port_wait` ends on work or on death.
    This is Fuchsia's pattern (shared memory plus a channel or eventpair), and Linux's convention made compulsory. It fits OD379:
    liveness comes as a handle and death is PEER_CLOSED.
  - **The doorbell, today:** an event plus the channel's PEER_CLOSED, bound on one port, which is netd's setup with a death notice
    added, so its safety poll has nothing left to do. **After K1** (`object_signal_peer`, from the agent's IPC rationalization
    document): ring a user signal bit on the channel itself, so one object carries both doorbell and liveness, with no port rights and
    no forged keys (Zircon's `object_signal_peer` on an eventpair). K1 is additive, so the freeze allows it.
  - **Not `port_queue` across a trust boundary.** A `WRITE` handle on a port lets the peer post any key and spend the queue quota
    (OD378), so an untrusted peer could forge another source's key or flood the queue.
  - **The futex doorbell stays only where the peer cannot die alone:** rings between threads of one process. A thread can still
    exit, so the consumer either waits on a port or the ring notes the thread's exit. The flag protocol already skips the wake when
    nobody sleeps, so the port's extra cost (OBJ, which OD278 avoided) is paid only when a side actually sleeps.
  - **Priority: rings donate none, said out loud.** Narrow CONCURRENCY rule 3 so inheritance applies where a single known thread will
    do the work (calls, PI locks, walkers). For rings, ports and events, "certain to happen" means "it happens, or the peer's death
    is reported". Changing the rule needs the owner's approval.
    - **Worst case:** priority inversion. A high-priority client's request waits in a ring behind a low-priority server that
      medium-priority work is starving.
    - **The real-OS answer:** servers that feed rings run at a configured priority (QNX thread pools, Linux RT-class daemons);
      latency-sensitive requests use `channel_call`, which donates; rings are for bulk throughput.
    - **For SIO2 and SIO3:** say which paths are ring paths and so get no donation.
