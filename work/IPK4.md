---
id: IPK4
kind: slice
title: "Kernel: the system-wide cap on queued bytes goes; messages, packets and bindings charge their job what they really take, port teardown is sliced, and one wake has a bound of its own"
area: ipc
horizon: long
complexity: H
change_risk: H
epic: ipc-kernel
blocked_by: [IPK2]
refs: [IPK0, OD406, OD407, OD430, KERNEL-V1-SPEC, INVARIANTS, SYSCALLS]
---

## Today

- The cap is RAM / 32 (`kcore/src/limits.rs`), one counter moved by compare-and-swap on every message, packet and binding (`meter_try_add`, `meter_take_up_to`, `meter_sub`; `kcore/src/object.rs:1969-2025`). Users: exception places (`ipc.rs:2178`), staged replies (:2876), messages (:3677), bindings (:5205), packets (:5593, `ipc_hot.rs:1631`).
- It is also the stated bound (KW1) on three pieces of work: a wake that tells every binding of an object in one hold (`cascade_in`), `prune_port` (:5058-5107), and a port's destruction, which frees every slot at once (`dying.rs`).
- It bounds two more things nobody lists: the collector reads a channel's whole queue under its lock in one unit (`ksys/src/collect.rs:439-441`, :652), and the bindings of **one port**, which `port_wait_many` and a commit of a bound object rest on (comment at `ipc.rs:5262`).
- The memory is real and already inside the machine's commit: the heap refuses with NO_MEMORY. What is wrong is the charge: `Message::cost`, 64 bytes a packet and 32 a binding are less than the allocator gives out.

## The change

1. **Charge true sizes.** Each record charges its job `job::charged_bytes` of what it allocates (`kcore/src/job.rs:231`), still as `IpcBytes`, so the job's limit keeps its meaning. Measure a binding and a packet and put the figures in `record_bytes.rs`.
2. **Slice the teardowns.** `prune_port` and port destruction free at most `RELEASE_UNITS` slots a step through the dying worklist, as a channel's queue does.
3. **Bound a wake by what it walks:** at most 65,536 bindings on one object (`MAX_BINDINGS_PER_OBJECT`, a bound on the work of one call, OD406 (3)), checked at `port_bind`: QUOTA past it. Do not slice the cascade: telling bindings in separate holds lost wake-ups before (comments at `observe.rs:1732-1742`).
   A port's own bindings get the same figure.
4. **The collector** follows a queue in slices: at most 256 messages a unit, and only those that carry handles, through a per-end list of them kept by the send and the read. The cursor is the message's serial. A message sent after the pass began is shaded by the existing write barrier at the send, and one taken out is shaded at the read, so a queue that changes between slices loses nothing: state that in INVARIANTS and check it in the collector's model.
5. **Delete** `ipc_cap`, the three meter functions, `Backstops::ipc_bytes`, `MAX_IPC_BYTES` and `exception_hold`'s branch for a meter refusal.
6. **Reword** every row that names the cap: the work-class column in SYSCALLS.md (`capped(queued bytes)`), NO_MEMORY's description, KW1 in INVARIANTS, and KERNEL-V1-SPEC 2.5 by the approved amendment.

## Acceptance

- **Host:** charges return to zero after random sends, posts, binds and destruction; `ledger_model.rs` and `job_ipc_quota.rs` compare with the true sizes.
- **Host, work count:** destroying a port with 100,000 packets takes steps of at most `RELEASE_UNITS`, and a wake with one interested binding among 10,000 other objects' examines one. A collector pass over a channel with 100,000 messages, three with handles, examines three, in units of at most 256.
- **Suite:** `a_job_that_fills_its_queues_refuses_nobody_else` (fails today at RAM / 32), `an_object_takes_65536_bindings_and_no_more`, `a_port_with_many_packets_is_destroyed_in_steps`.
- A grep in the docs check refuses `ipc_cap`. Census boot. **Fable review.**
