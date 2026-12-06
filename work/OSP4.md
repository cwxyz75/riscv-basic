---
id: OSP4
kind: slice
title: "obj-split 4: per-object locks for channels, sockets, events, ports and timers; copies and allocation outside every lock"
area: sched
horizon: long
complexity: H
change_risk: H
epic: obj-split
blocked_by: [OSP3]
refs: [OSP0, OD276, OD277, T70, W-SPEC, PQ1, TM1, DC1, PK1, X3, X7, KW1, docs/prompts/sync-scale.md]
---

**What.** T70's PR 4, with W-SPEC's amendment of 2026-12-04 under per-object locks.

**Objects under their own locks.**
- Channels, sockets, events and timers each have their own `OBJ` instance; a pair takes both ends ascending by `ObjId`.
- Their observers (WOB) live under that lock.
- A mutation that lists a binding takes the port's `PORTQ`.
- `channel_write`, `channel_read`, `channel_read_txid`, `channel_call`, `socket_*`, `event_signal`, `port_*` and `object_wait` take
  no `OBJ0`.

**Timers.**
- A timer's queue entry is under its hart's `TIMERQ`. `timer_set` and `timer_cancel` take the timer's `OBJ`, then `TIMERQ`.
- Expiry takes `TIMERQ`, pops what is due, releases it, then raises each timer's signal under that timer's `OBJ`.
- TM1 still holds: a destroyed or cancelled timer never fires. The pop and the destroy race on the timer's `OBJ`, and the slot is
  retired by epoch.

**Copies and allocation outside every lock (K6).**
- A message's bytes are staged and allocated before the channel's lock; the staged buffer is **moved** into the message, not
  copied again.
- A large read is taken out of the queue under the lock and copied out after.
- Small user copies happen with no object lock held. A user copy faults, and faults take `AS` and the memory locks, which come
  after `OBJ` in the order: so copy before or after, never inside.
- `socket_read_in`'s buffer is built outside the lock; `handle_gone`'s reserve and `dequeued_calls` are prepaid.

**Donation.** DC1 holds: the edge is made when the request is read, under the channel's lock, with `PI` after it in the order.

**Acceptance, written first.**
- The observer models (WOB1) run with per-object locks in loom: two pairs on two harts never contend, and a write to a pair races
  a close of its peer with no lost wake (PK1).
- `kcore/tests/timer_model.rs` extended: expiry against set, cancel and destroy with the two-step expiry. Negative control: raise
  the signal under `TIMERQ` without the timer's lock.
- Suite `pairs_on_different_harts_share_no_lock`: two `channel_call` pairs on two harts. KSC1's counters show no contended take of
  any class but their own pair's and the classes later epics remove (OD312: `JOBS`, `FRAME`, `PALLOC`, `HEAP`, `VMOSTORE`, `Tt`, `PI`), and
  no `OBJ0` take.
- Suite `a_big_message_is_copied_outside_the_lock`: the channel's lock hold time for a 64 KiB write is that of a small one, within
  the latency trace's resolution.
- Existing channel, socket, port, timer and call suites stay green (CI).
- INVARIANTS: lock order, PQ1, TM1, DC1, C3b, X3; SYSCALLS.md's execution model.

**Review.** **Fable**, in this PR. **Smoke checkpoint** after it merges (`gh workflow run ci.yml --ref epic/obj-split`).
**PR.** One PR into `epic/obj-split`.
