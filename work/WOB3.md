---
id: WOB3
kind: slice
title: "wake-observers 3: the EDGE binding mode on ports (Linux EPOLLET semantics)"
area: ipc
horizon: long
complexity: M
change_risk: M
epic: wake-observers
blocked_by: [WOB2]
refs: [WOB0, OD277, OD280, W-SPEC, PQ1, EPL3, docs/prompts/sync-scale.md]
---

**What.** W-SPEC's amendment of 2026-12-04, item 3.
- `port_bind` accepts the flag `EDGE` (`abi::port_flags`; the engineer picks the bit and records it in an OD entry).
- An EDGE binding is listed ready each time a mutation of its object asserts a bit of its mask, and stays listed once, coalesced,
  until a poll takes it. The poll reports the bits asserted since the last report, and the binding is then quiet until the next
  such mutation, whatever the level.
- `EDGE | ONESHOT` reports once, then is disarmed until `port_rearm`; `port_rearm` on an EDGE binding re-arms it without
  reporting the current level.
- **What counts as "asserts":** a mutation that writes the bit to 1, whether or not it was already 1. For a channel or socket that
  is each message or each write that arrives. Spell out in SYSCALLS.md which operations assert which signals.
- ABI bump; SYSCALLS.md `port_bind`; `abi_conformance.rs`; `syscall-tests.tsv`; `rt::sys`.

**Acceptance, written first.**
- `observer_model` EDGE cases against a reference that counts assertions since the last report.
- Suite `an_edge_binding_reports_each_arrival`:
  - two messages written with no read in between give one report;
  - a third written after that report gives another, though READABLE never went to 0;
  - a level binding on the same channel keeps reporting while readable;
  - `EDGE | ONESHOT` stays quiet until rearmed.
- `abi-conformance` rows.

**Review.** **Fable** (contract), in this PR. **PR.** One PR into `epic/wake-observers`.
