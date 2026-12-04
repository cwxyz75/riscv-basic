---
id: SIO1
kind: slice
title: "server-io 1: rt::ring: a shared-VMO ring with a futex or port-packet doorbell; netd and netdrv on it"
area: ipc
horizon: long
complexity: M
change_risk: M
epic: server-io
refs: [SIO0, OD278, netring, docs/prompts/sync-scale.md]
---

**What.** OD278 D4. A reusable ring in `rt`, generalised from `netring`.
- **Layout.** A shared VMO holds a header and a ring of fixed-size records: single-producer single-consumer, plus a
  multi-producer variant.
- **Indices.** Head and tail indices with acquire and release ordering.
- **Doorbell.** The consumer sleeps on a futex on the tail (SHARED, OF4), or on a `port_queue` packet when it already waits on a
  port. The producer rings only when the consumer has said it sleeps (a "waiting" flag), so a busy ring makes no system calls.
- **Backpressure.** The producer waits on a "room" doorbell the same way.
- **Placement.** The pure logic (indices, the flag protocol) is a `forbid(unsafe_code)` module over an abstract memory, so loom can
  run it. The VMO mapping is the thin unsafe layer.
- **Migration.** netd and netdrv move from `netring` to it. `netring` is deleted, or becomes a thin user of it if its frame layout
  is specific.

**Acceptance, written first.**
- Loom and shuttle: no lost doorbell (a producer that publishes while the consumer decides to sleep). Negative controls: the flag
  read before the publish; the consumer sleeping without re-checking. No record is lost or duplicated, and backpressure works.
- A host count: a producer and consumer that both stay busy make zero system calls for N records.
- The network suites stay green with netd and netdrv on the new ring (CI and the epic gate).

**Review.** Default. **PR.** One PR into `epic/server-io`.
